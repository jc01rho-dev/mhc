use crate::{
    continuation::*,
    runtime::GoalRuntime,
    types::{Goal, GoalStatus},
};
use maho_ext_api::{
    ExtensionApi, ExtensionContext, ExtensionEvent, ExtensionFailure, ExtensionFuture,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

pub const TODO_WAITING_STATUS_KEY: &str = "todo-waiting";

/// A turn-end liveness report deferred until the host decides how the agent_end continues (senpi#3900).
struct PendingTurnEndReport {
    goal: Option<Goal>,
    todo_outcome: Option<String>,
    deadline_stop: bool,
    continuation_pending: bool,
}

pub struct GoalDelivery {
    runtime: Arc<GoalRuntime>,
    reference: crate::accounting_hooks::GoalStoreReference,
    now: Arc<dyn Fn() -> f64 + Send + Sync>,
    api: Arc<ExtensionApi>,
    pending: Arc<AtomicBool>,
    admission: tokio::sync::Mutex<()>,
    timer: tokio::sync::Mutex<crate::monitor_timer::GoalContinuationTimer>,
    wait: tokio::sync::Mutex<crate::wait_ticker::GoalWaitTicker>,
    context: Mutex<Option<ExtensionContext>>,
    subscriptions: Mutex<Vec<maho_ext_api::BusSubscription>>,
    todo_backstop: Mutex<crate::todo_owed_backstop::TodoOwedBackstop>,
    pub lifecycle: Arc<crate::lifecycle_facts::GoalLifecycleCollector>,
    neutral_lifecycle: Mutex<Option<Arc<maho_ext_api::goal_lifecycle::GoalLifecycleService>>>,
    last_facts: Arc<Mutex<Option<crate::lifecycle_facts::GoalLifecycleFacts>>>,
    last_agent_end: Arc<Mutex<Option<maho_core::agent_abort_provenance::AgentEndEvent>>>,
    last_todo_outcome: Arc<Mutex<Option<String>>>,
    /// The id of an entry such that no entry on the branch up to and including it holds a
    /// non-empty todo state, as of the last `agent_end` (see `agent_end_branch`).
    todo_free_through: Mutex<Option<String>>,
    pending_report: Mutex<Option<PendingTurnEndReport>>,
}
impl GoalDelivery {
    pub fn new(
        runtime: Arc<GoalRuntime>,
        reference: crate::accounting_hooks::GoalStoreReference,
        now: Arc<dyn Fn() -> f64 + Send + Sync>,
        api: &ExtensionApi,
    ) -> Self {
        Self {
            runtime,
            reference,
            now: now.clone(),
            api: Arc::new(ExtensionApi::new(
                api.registered.clone(),
                api.profile.clone(),
                api.events.clone(),
                api.runtime.clone(),
            )),
            pending: Arc::new(AtomicBool::new(false)),
            admission: Default::default(),
            timer: Default::default(),
            wait: tokio::sync::Mutex::new(crate::wait_ticker::GoalWaitTicker::new(
                Arc::new(|ctx, status| {
                    if ctx.has_ui {
                        ctx.ui
                            .set_status(crate::wait_ticker::GOAL_WAIT_STATUS_KEY, status);
                    }
                    Ok(())
                }),
                now,
            )),
            context: Mutex::new(None),
            subscriptions: Mutex::new(Vec::new()),
            todo_backstop: Default::default(),
            lifecycle: Default::default(),
            neutral_lifecycle: Default::default(),
            last_facts: Default::default(),
            last_agent_end: Default::default(),
            last_todo_outcome: Default::default(),
            todo_free_through: Mutex::new(None),
            pending_report: Mutex::new(None),
        }
    }
    /// `session_tree` in goal/index.ts: a tree move restarts the todo-owed reminder chain.
    pub fn reset_todo_chain(&self) {
        self.todo_backstop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reset_chain();
    }
    pub fn queue_callback(self: &Arc<Self>) -> crate::command_registration::QueueGoalContinuation {
        let owner = self.clone();
        Arc::new(move |ctx, goal| {
            let owner = owner.clone();
            Box::pin(async move {
                owner
                    .queue(ctx, goal, GoalContinuationPath::SessionStart)
                    .await
            })
        })
    }
    /// senpi#4085/#7449: a provider-recovery wake re-checking a limit wait spends no continuation
    /// budget, whether triggered by the timer or on `AgentSettled` after coming due while busy.
    fn is_provider_recovery_limit_wait(ctx: &ExtensionContext, path: GoalContinuationPath) -> bool {
        path == GoalContinuationPath::ProviderRecovery
            && crate::session_start_continuation::read_trailing_goal_continuations(
                &ctx.session_manager.get_branch(),
            )
            .waiting_out_limit
    }
    /// `#armLimitWait`'s park: a limit that outlasted its re-checks leaves the goal active but waiting for input.
    ///
    /// ADAPTATION(goal/monitor-continuation.ts): upstream also wakes the wait on a sign-in or an account block
    /// reset; mhc has no such wake here, so the notice names input only.
    fn announce_limit_wait_parked(&self, ctx: &ExtensionContext, goal_id: &str) {
        let wakes = crate::provider_retry::GOAL_LIMIT_WAIT_WAKE_LIMIT;
        self.api.events.emit(
            crate::monitor_continuation::GOAL_LIMIT_WAIT_PARKED_EVENT,
            &serde_json::json!({"goalId": goal_id, "wakes": wakes}),
        );
        if ctx.has_ui {
            ctx.ui.notify(
                &format!(
                    "Goal paused: the provider kept refusing for a usage limit through {wakes} re-checks. It resumes on your next message."
                ),
                maho_ext_api::NotificationType::Warning,
            );
        }
    }
    async fn queue(
        &self,
        ctx: &ExtensionContext,
        goal: &Goal,
        path: GoalContinuationPath,
    ) -> Result<(), ExtensionFailure> {
        self.queue_limit_wait(ctx, goal, path, false, None).await
    }
    /// senpi `resumeProviderRetryAfterRestart` (senpi#7449): a restart reopened a goal whose newest run ended on a
    /// provider error, so the goal waits out that run's retry backoff instead of asking the provider again during
    /// start. Answers whether it re-armed one. Mirrors the upstream guard: only a startup or resume with engine
    /// turns not held re-arms; held turns ask nothing anyway and keep the held wake the queue path records
    /// (senpi#3853), and a fork keeps its immediate re-check.
    async fn resume_provider_retry_after_restart(
        &self,
        ctx: &ExtensionContext,
        goal: &Goal,
        reason: maho_ext_api::SessionReason,
    ) -> Result<bool, ExtensionFailure> {
        if !matches!(
            reason,
            maho_ext_api::SessionReason::Startup | maho_ext_api::SessionReason::Resume
        ) || ctx.engine_turns_held()?
        {
            return Ok(false);
        }
        let branch = ctx.session_manager.get_branch();
        // `failure` the helper maps a poison error to an `ExtensionFailure`; the trailing failure is named
        // distinctly so the helper cannot be shadowed by it.
        let Some(trailing) =
            crate::session_start_continuation::read_trailing_provider_failure(&branch)
        else {
            return Ok(false);
        };
        self.runtime
            .monitor
            .lock()
            .map_err(failure)?
            .resume_provider_retry_after_restart(
                goal.clone(),
                &trailing,
                ctx.session_manager.session_id(),
                (self.now)(),
            );
        Ok(true)
    }

    /// `queueGoalContinuationForCurrentSession` (senpi#4085): a limit-wait wake — the session opened
    /// in the middle of a limit wait, or a held wake released onto a branch still waiting one out —
    /// re-checks the limit and spends no continuation budget.
    async fn queue_limit_wait(
        &self,
        ctx: &ExtensionContext,
        goal: &Goal,
        path: GoalContinuationPath,
        limit_wait: bool,
        wait_look_ms: Option<f64>,
    ) -> Result<(), ExtensionFailure> {
        let wait_look = wait_look_ms.is_some();
        let _admission = self.admission.lock().await;
        let current = crate::store::read_goal(&(self.reference)(ctx)).map_err(failure)?;
        let Some(goal) = current
            .as_ref()
            .filter(|current| current.id == goal.id && current.status == GoalStatus::Active)
        else {
            return Ok(());
        };
        // Unattended: record the wake in the held ledger instead of admitting a continuation.
        if ctx.engine_turns_held()? {
            ctx.note_held_wake("goal")?;
            return Ok(());
        }
        let branch = ctx.session_manager.get_branch();
        let todos = crate::todo_gate::branch_todos(&branch);
        let open = todos
            .iter()
            .filter(|todo| maho_ext_todotools::todo_format::is_incomplete_todo(todo))
            .count();
        let assistant = crate::lifecycle_helpers::last_assistant_from_entries(&branch);
        let signature = build_goal_continuation_signature(
            goal,
            open,
            todos.len(),
            &hash_assistant_text(&crate::lifecycle_helpers::last_assistant_text_from_entries(
                &branch,
            )),
        );
        let (hashes, streak, lengths, idle_streak, ask_waits, new_tool_effect) = {
            let monitor = self.runtime.monitor.lock().map_err(failure)?;
            (
                monitor.recent_normalized_output_hashes.clone(),
                monitor.toolless_continuation_streak,
                monitor
                    .consecutive_length_recoveries
                    .get(&goal.id)
                    .copied()
                    .unwrap_or(0),
                monitor.idle_reply_streak(),
                monitor.ask_user_wait_wakes(),
                monitor.last_turn_new_tool_effect,
            )
        };
        let input = GoalContinuationInput {
            goal: Some(goal),
            is_idle: ctx.is_idle(),
            has_pending_messages: ctx.has_pending_messages()?,
            path,
            last_stop_reason: assistant.as_ref().map(|message| message.stop_reason),
            last_turn_was_malformed_tool_use: assistant
                .as_ref()
                .is_some_and(is_malformed_tool_use_turn),
            consecutive_continuations: goal.consecutive_continuations.unwrap_or(0),
            last_continuation_signature: goal.last_continuation_signature.as_deref(),
            current_signature: Some(&signature),
            new_tool_effect,
            consecutive_length_recoveries: lengths,
            recent_normalized_output_hashes: &hashes,
            idle_reply_streak: idle_streak,
            ask_user_wait_wakes: ask_waits,
            toolless_continuation_streak: streak,
            continuation_pending: self.pending.load(Ordering::Acquire),
            last_turn_stuck_on_context_overflow:
                crate::lifecycle_helpers::is_last_turn_stuck_on_context_overflow(
                    ctx,
                    assistant.as_ref(),
                ),
            limit_wait,
            wait_look,
        };
        let (recorded, verdict) = crate::lifecycle_helpers::admit_and_report_goal_continuation(
            &self.api,
            ctx,
            &(self.reference)(ctx),
            &input,
            ((self.now)() / 1000.0).floor() as u64,
        )
        .await?;
        if let (Some(recorded), Ok(verdict)) = (
            recorded.as_ref(),
            crate::monitor_continuation_types::ContinuingGoalContinuationVerdict::try_from(verdict),
        ) {
            self.pending.store(true, Ordering::Release);
            let content = {
                let mut monitor = self.runtime.monitor.lock().map_err(failure)?;
                if verdict.prompt == ContinuationPrompt::Minimal {
                    *monitor
                        .consecutive_length_recoveries
                        .entry(goal.id.clone())
                        .or_default() += 1;
                }
                monitor.build_continuation_content(&self.api, ctx, recorded, verdict, wait_look)
            };
            if let Err(error) =
                crate::lifecycle_helpers::queue_hidden_goal_prompt(&self.api, content)
            {
                self.pending.store(false, Ordering::Release);
                return Err(error);
            }
            // Only a timed look whose prompt was actually queued is answered by the next turn.
            if let Some(delay_ms) = wait_look_ms {
                self.runtime
                    .monitor
                    .lock()
                    .map_err(failure)?
                    .answering_wait_check_ms = Some(delay_ms);
            }
        }
        self.runtime
            .sync_continuation_goal(ctx, recorded.as_ref())
            .await
    }
    /// `held_wakes_released` in goal/index.ts (senpi#4085, 83b8fc2bb9): the wake of a released hold reads
    /// the branch again, so a goal that was waiting out a limit re-checks it and spends no budget.
    async fn queue_released_wake(
        &self,
        ctx: &ExtensionContext,
        goal: &Goal,
    ) -> Result<(), ExtensionFailure> {
        let trailing = crate::session_start_continuation::read_trailing_goal_continuations(
            &ctx.session_manager.get_branch(),
        );
        self.queue_limit_wait(
            ctx,
            goal,
            GoalContinuationPath::SessionStart,
            trailing.waiting_out_limit,
            None,
        )
        .await
    }
    async fn backstop(
        &self,
        ctx: &ExtensionContext,
        goal: &Goal,
        parked: Option<&crate::parked_wait::ParkedGoalWait>,
    ) -> Result<(), ExtensionFailure> {
        let seconds = ctx.get_prompt_cache_goal_backstop_max_seconds()?;
        let minutes = ctx.get_ask_user_settings()?.timeout_minutes;
        let question = if minutes.is_finite() && minutes > 0.0 {
            minutes * 60000.0
        } else {
            1800000.0
        };
        // PERF-DIVERGENCE(senpi goal delivery): upstream clones the whole branch to find the last assistant message; we fetch only the branch tail up to the newest parseable assistant message. The selected message is identical.
        let (_, tail) = ctx
            .session_manager
            .get_branch_tail(0, &mut |data: &serde_json::Value| {
                data.get("type").and_then(serde_json::Value::as_str) == Some("message")
                    && data.get("message").is_some_and(|message| {
                        message.get("role").and_then(serde_json::Value::as_str) == Some("assistant")
                            && serde_json::from_value::<maho_ai::types::AssistantMessage>(
                                message.clone(),
                            )
                            .is_ok()
                    })
            });
        let usage = crate::lifecycle_helpers::last_assistant_from_entries(&tail).map(|message| {
            (
                message.usage.cache_read as f64,
                message.usage.cache_write as f64,
            )
        });
        let cache = crate::cache_warm::estimate_cache_warm_metrics(
            ctx.model.as_ref(),
            &maho_ext_api::process_env::vars(),
            usage,
        );
        let schedule = self
            .runtime
            .monitor
            .lock()
            .map_err(failure)?
            .rearm_monitor_backstop(
                goal,
                parked.and_then(|wait| wait.timer.as_ref()),
                (self.now)(),
                seconds,
                question,
                cache,
            );
        if let Some(schedule) = schedule {
            crate::monitor_continuation::publish_monitor_schedule(
                &self.api,
                &schedule,
                parked.is_none(),
            )?;
        }
        Ok(())
    }
    /// `/goal-wake`: store the mode for this session, park or release the monitor wait, and re-arm
    /// the wait a release left to schedule (senpi d5c7a6d8b).
    pub async fn set_goal_wake_mode(
        self: &Arc<Self>,
        ctx: &ExtensionContext,
        mode: crate::goal_wake::GoalWakeMode,
    ) -> Result<(), ExtensionFailure> {
        self.api.append_entry(
            crate::goal_wake::GOAL_WAKE_MODE_ENTRY_TYPE,
            Some(crate::goal_wake::goal_wake_mode_entry_data(
                mode,
                ctx.session_manager.session_id(),
            )),
        )?;
        let goal = crate::store::read_goal(&(self.reference)(ctx)).map_err(failure)?;
        let release = {
            let mut monitor = self.runtime.monitor.lock().map_err(failure)?;
            monitor.sync_goal(goal.as_ref());
            let stop_held = crate::stop_pause::stop_hold_live(ctx);
            monitor.set_goal_wake_mode(mode, stop_held)
        };
        self.runtime.render_goal_wake_ui(ctx);
        if release
            && let Some(goal) = goal
                .as_ref()
                .filter(|goal| goal.status == GoalStatus::Active)
        {
            self.backstop(ctx, goal, None).await?;
        }
        self.reconcile(ctx).await
    }
    /// Goes on with the wait the branch records as parked, after a reload or in a new host (senpi dbe3480ea).
    async fn restore_parked_wait(
        &self,
        ctx: &ExtensionContext,
        goal: &Goal,
    ) -> Result<bool, ExtensionFailure> {
        if goal.status != GoalStatus::Active || goal.continuation_stopped_at.is_some() {
            return Ok(false);
        }
        let Some(parked) =
            crate::parked_wait::find_parked_goal_wait(&ctx.session_manager.get_branch(), &goal.id)
        else {
            return Ok(false);
        };
        let seconds = ctx.get_prompt_cache_goal_backstop_max_seconds()?;
        let minutes = ctx.get_ask_user_settings()?.timeout_minutes;
        let question = if minutes.is_finite() && minutes > 0.0 {
            minutes * 60000.0
        } else {
            1800000.0
        };
        let (restored, schedule) = {
            let mut monitor = self.runtime.monitor.lock().map_err(failure)?;
            monitor.sync_goal(Some(goal));
            monitor.restore_parked_wait(goal, &parked, (self.now)(), seconds, question)
        };
        if !restored {
            return Ok(false);
        }
        if let Some(schedule) = schedule {
            crate::monitor_continuation::publish_monitor_schedule(&self.api, &schedule, false)?;
        }
        Ok(true)
    }
    /// Records the wait a turn's messages now stand in front of, so a restart still finds it past them
    /// (senpi dbe3480ea).
    fn record_parked_wait(&self, goal: &Goal) -> Result<(), ExtensionFailure> {
        let data = {
            let monitor = self.runtime.monitor.lock().map_err(failure)?;
            let state = monitor.goal_wake_state();
            if !state.parked
                && monitor.scheduled_continuation()
                    != Some(crate::wait_progress::GoalWaitKind::Monitor)
            {
                return Ok(());
            }
            let mut data = serde_json::json!({
                "goalId": goal.id,
                "wakeSources": monitor.wake_source_snapshot(),
                "toldNotices": monitor.told_notices(),
            });
            if let Some(schedule) = &monitor.scheduled_cache {
                data["iteration"] = serde_json::json!(schedule.iteration);
                data["delayMs"] = serde_json::json!(schedule.delay_ms);
                data["dueAtMs"] = serde_json::json!(schedule.due_at_ms);
                if let Some(cache) = &schedule.cache {
                    data["cache"] = serde_json::to_value(cache).map_err(failure)?;
                }
                if monitor.quiet_wait_ms.is_some() && !state.question_pending {
                    data["quiet"] = serde_json::json!(true);
                }
            }
            data
        };
        self.api
            .append_entry(crate::parked_wait::GOAL_WAIT_PARKED_ENTRY_TYPE, Some(data))
    }
    pub async fn reconcile(
        self: &Arc<Self>,
        ctx: &ExtensionContext,
    ) -> Result<(), ExtensionFailure> {
        let pending = self
            .runtime
            .monitor
            .lock()
            .map_err(failure)?
            .take_pending_schedule();
        if let Some((schedule, append_card)) = pending {
            crate::monitor_continuation::publish_monitor_schedule(
                &self.api,
                &schedule,
                append_card,
            )?;
        }
        let weak = Arc::downgrade(self);
        let context = ctx.clone();
        let reports_weak = Arc::downgrade(self);
        let reports_context = ctx.clone();
        self.timer
            .lock()
            .await
            .sync_monitor(
                self.runtime.monitor.clone(),
                self.now.clone(),
                ctx.clone(),
                Arc::new(move |due| {
                    let owner = weak.upgrade();
                    let ctx = context.clone();
                    Box::pin(async move {
                        if let Some(owner) = owner {
                            let sources = owner
                                .runtime
                                .monitor
                                .lock()
                                .map_err(failure)?
                                .wake_source_snapshot();
                            crate::monitor_continuation::publish_monitor_resume(
                                &owner.api, &due, &sources,
                            )?;
                            if due.path == crate::continuation::GoalContinuationPath::MonitorDelayed
                            {
                                owner
                                    .runtime
                                    .monitor
                                    .lock()
                                    .map_err(failure)?
                                    .note_monitor_wake_admitted();
                            }
                            let limit_wait = Self::is_provider_recovery_limit_wait(&ctx, due.path);
                            owner
                                .queue_limit_wait(
                                    &ctx,
                                    &due.goal,
                                    due.path,
                                    limit_wait,
                                    due.wait_look.then_some(due.delay_ms),
                                )
                                .await?;
                            owner.wait.lock().await.stop().await?;
                        }
                        Ok(())
                    })
                }),
                Arc::new(move || {
                    let owner = reports_weak.upgrade();
                    let ctx = reports_context.clone();
                    Box::pin(async move {
                        match owner {
                            Some(owner) => reconcile_after_report_grace(owner, ctx).await,
                            None => Ok(()),
                        }
                    })
                }),
            )
            .await?;
        self.runtime.render_goal_wake_ui(ctx);
        let (timer, counts) = {
            let monitor = self.runtime.monitor.lock().map_err(failure)?;
            (monitor.armed_timer, monitor.wake_source_snapshot())
        };
        let mut wait = self.wait.lock().await;
        if let Some(timer) = timer.filter(|_| ctx.has_ui) {
            wait.sync(
                ctx.clone(),
                crate::wait_progress::GoalWaitLabelInput {
                    kind: timer.kind,
                    remaining_ms: (timer.due_at_ms - (self.now)()).max(0.0),
                    total_ms: timer.total_ms,
                    channel_counts: counts,
                },
            )
            .await?;
        } else {
            wait.stop().await?;
        }
        Ok(())
    }
    fn subscribe(self: &Arc<Self>, ctx: &ExtensionContext) {
        *self
            .context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ctx.clone());
        let executor = tokio::runtime::Handle::current();
        let mut subscriptions = self
            .subscriptions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        subscriptions.clear();
        for event in [
            "terminal_monitor_state",
            "wake_source_state",
            "continuation_hold_state",
            crate::store_changed_event::GOAL_STORE_CHANGED_EVENT,
        ] {
            let owner = Arc::downgrade(self);
            let executor = executor.clone();
            subscriptions.push(self.api.events.on(
                event,
                Arc::new(move |data| {
                    let Some(owner) = owner.upgrade() else {
                        return;
                    };
                    let context = owner
                        .context
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let data = data.clone();
                    executor.spawn(async move {
                        let Some(ctx) = context else {
                            return;
                        };
                        if owner
                            .context
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .as_ref()
                            .is_none_or(|active| {
                                active.session_manager.session_id()
                                    != ctx.session_manager.session_id()
                            })
                        {
                            return;
                        }
                        let result = async {
                            if event == crate::store_changed_event::GOAL_STORE_CHANGED_EVENT
                                && crate::store_changed_event::is_goal_store_changed_event(&data)
                                && let Some(goal) = owner
                                    .runtime
                                    .store_changed_with_context(
                                        &crate::store_changed_event::GoalStoreChangedEvent {
                                            thread_id: data["threadId"]
                                                .as_str()
                                                .unwrap_or("")
                                                .into(),
                                            ctx: Some(ctx.clone()),
                                        },
                                    )
                                    .await?
                            {
                                owner
                                    .queue(&ctx, &goal, GoalContinuationPath::SessionStart)
                                    .await?;
                            }
                            owner.reconcile(&ctx).await
                        }
                        .await;
                        if let Err(error) = result
                            && !crate::stale_context::is_stale_extension_context_error(&error)
                        {
                            ctx.ui
                                .notify(&error.message, maho_ext_api::NotificationType::Error);
                        }
                    });
                }),
            ));
        }
    }
    /// senpi `reportPendingEnd`: an agent_end whose continuation the host decided reports its liveness now
    /// (senpi#3900). An earlier `agent_settled` walk can run detached (omo#11419), so only a decided end is
    /// consumed.
    async fn report_pending_turn_end(
        &self,
        ctx: &ExtensionContext,
    ) -> Result<(), ExtensionFailure> {
        if self.pending_report.lock().map_err(failure)?.is_none() {
            return Ok(());
        }
        let Some(continuation) = ctx.last_agent_end_continuation()? else {
            return Ok(());
        };
        let Some(state) = self.pending_report.lock().map_err(failure)?.take() else {
            return Ok(());
        };
        let ended = self
            .last_agent_end
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(ended) = ended else {
            return Ok(());
        };
        let branch = ctx.session_manager.get_branch();
        let input = crate::turn_end_liveness_report::collect_turn_end_liveness_input(
            ctx,
            (&ended, &branch, Some(continuation)),
            state.goal.as_ref(),
            state.todo_outcome.as_deref(),
            (state.deadline_stop, state.continuation_pending),
            &*self.runtime.monitor.lock().map_err(failure)?,
            (self.now)() as i64,
        )?;
        crate::turn_end_liveness_report::report_turn_end_liveness(&self.api, ctx, &input, &branch);
        if let Some(service) = self.neutral_lifecycle.lock().map_err(failure)?.as_ref() {
            service.turn_end(serde_json::to_value(&input).map_err(failure)?);
        }
        *self.last_facts.lock().map_err(failure)? =
            Some(crate::lifecycle_facts::GoalLifecycleFacts {
                goal: state.goal,
                input: Some(input),
                todo_outcome: state.todo_outcome,
            });
        Ok(())
    }

    pub async fn event(
        self: &Arc<Self>,
        event: &ExtensionEvent,
        ctx: &ExtensionContext,
        goal: Option<&Goal>,
    ) -> Result<(), ExtensionFailure> {
        // The wait an AgentSettled arm took is queued in the tail below, with the same admission as every other delivery.
        let mut settled_due: Option<crate::monitor_continuation::DueGoalContinuation> = None;
        // Pin goal/index.ts session_start/session_tree/agent_start: the todo-waiting footer status
        // describes only the turn that just ended, so every new turn or branch change clears it.
        if matches!(
            event,
            ExtensionEvent::SessionStart(_)
                | ExtensionEvent::SessionTree { .. }
                | ExtensionEvent::AgentStart
        ) {
            ctx.ui.set_status(TODO_WAITING_STATUS_KEY, None);
        }
        match event {
            ExtensionEvent::SessionTree { .. } => {
                self.todo_backstop.lock().map_err(failure)?.reset_chain();
                *self.todo_free_through.lock().map_err(failure)? = None;
                return Ok(());
            }
            ExtensionEvent::SessionStart(start) => {
                let neutral = maho_ext_api::goal_lifecycle::goal_lifecycle_service(
                    ctx.session_manager.session_id(),
                );
                let publish = neutral.clone();
                let events = self.api.events.clone();
                let session_id = ctx.session_manager.session_id().to_owned();
                self.lifecycle
                    .on_goal_lifecycle_change(Arc::new(move |goal| {
                        publish.transition(goal.map(|goal| {
                            maho_ext_api::goal_lifecycle::LifecycleGoal {
                                id: goal.id.clone(),
                                status: match goal.status {
                                    GoalStatus::Active => "active",
                                    GoalStatus::Paused => "paused",
                                    GoalStatus::Blocked => "blocked",
                                    GoalStatus::Complete => "complete",
                                }
                                .into(),
                                continuation_stopped: goal.continuation_stopped_at.is_some(),
                            }
                        }));
                        events.emit(
                            "goal_lifecycle_facts",
                            &serde_json::json!({"sessionId":session_id,"goal":goal}),
                        );
                    }));
                *self.neutral_lifecycle.lock().map_err(failure)? = Some(neutral);
                self.lifecycle.goal_lifecycle_changed(goal);
                crate::lifecycle_facts::bind_session_lifecycle(
                    &(self.reference)(ctx),
                    &self.lifecycle,
                );
                self.todo_backstop.lock().map_err(failure)?.reset_chain();
                *self.todo_free_through.lock().map_err(failure)? = None;
                *self
                    .last_agent_end
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                *self
                    .last_todo_outcome
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                *self
                    .last_facts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                *self.pending_report.lock().map_err(failure)? = None;
                let reference = self.reference.clone();
                let context = ctx.clone();
                let monitor = self.runtime.monitor.clone();
                let pending = self.pending.clone();
                let now = self.now.clone();
                let last_agent_end = self.last_agent_end.clone();
                let last_todo_outcome = self.last_todo_outcome.clone();
                self.lifecycle.register_goal_lifecycle_collector(Arc::new(
                    move |restored_end: Option<
                        &maho_core::agent_abort_provenance::AgentEndEvent,
                    >,
                          changed_goal: Option<Option<&Goal>>| {
                        let goal = match changed_goal {
                            Some(None) => None,
                            Some(Some(goal)) => Some(goal.clone()),
                            None => crate::store::read_goal(&reference(&context)).unwrap_or_else(
                                |error| {
                                    maho_ext_api::diagnostic(&format!(
                                        "goal lifecycle read failed: {error}"
                                    ));
                                    None
                                },
                            ),
                        };
                        let last_end = last_agent_end
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        let end = last_end.or_else(|| restored_end.cloned());
                        let todo_outcome = last_todo_outcome
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        let input = if let Some(ref end_event) = end {
                            let monitor = monitor
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let branch = context.session_manager.get_branch();
                            let continuation =
                                context.last_agent_end_continuation().unwrap_or(None);
                            match crate::turn_end_liveness_report::collect_turn_end_liveness_input(
                                &context,
                                (end_event, &branch, continuation),
                                goal.as_ref(),
                                todo_outcome.as_deref(),
                                (
                                    crate::turn_end_liveness_report::deadline_stop_pending(&branch),
                                    pending.load(Ordering::Acquire),
                                ),
                                &monitor,
                                now() as i64,
                            ) {
                                Ok(input) => Some(input),
                                Err(error) => {
                                    maho_ext_api::diagnostic(&format!(
                                        "goal lifecycle collection failed: {error}"
                                    ));
                                    None
                                }
                            }
                        } else {
                            None
                        };
                        crate::lifecycle_facts::GoalLifecycleFacts {
                            goal,
                            input,
                            todo_outcome,
                        }
                    },
                ));
                self.pending.store(false, Ordering::Release);
                self.subscribe(ctx);
                if let Some(goal) = goal {
                    let reason = if start.reason == maho_ext_api::SessionReason::Resume {
                        "resume"
                    } else {
                        "startup"
                    };
                    if !self
                        .runtime
                        .maybe_prompt_resume_stopped_goal(
                            ctx,
                            reason,
                            Some(goal),
                            &self.queue_callback(),
                        )
                        .await?
                        && (start.reason != maho_ext_api::SessionReason::Reload
                            || goal.continuation_stopped_at.is_none())
                    {
                        let active = self
                            .runtime
                            .monitor
                            .lock()
                            .map_err(failure)?
                            .has_active_wake_sources();
                        let restored = self.restore_parked_wait(ctx, goal).await?;
                        if restored {
                            // senpi dbe3480ea: the host went on with the wait the branch records as parked.
                        } else if start.reason == maho_ext_api::SessionReason::Reload && active {
                            let parked = crate::parked_wait::find_parked_goal_wait(
                                &ctx.session_manager.get_branch(),
                                &goal.id,
                            );
                            self.backstop(ctx, goal, parked.as_ref()).await?;
                        } else {
                            // senpi#4085: refused limit wakes ran no turn, so they are not part of the
                            // unattended loop this flood guard bounds; the newest refused wake instead
                            // makes the opening wake a limit-wait re-check that spends no budget.
                            let trailing =
                                crate::session_start_continuation::read_trailing_goal_continuations(
                                    &ctx.session_manager.get_branch(),
                                );
                            if trailing.counted >= GOAL_CONTINUATION_CAP {
                                self.runtime.arm_suppressed_load_resume().await;
                                ctx.ui.notify(&format!("Goal auto-continuation suppressed for this resumed session ({} historical continuations). Send a message to resume.", trailing.counted), maho_ext_api::NotificationType::Info);
                            } else if self
                                .resume_provider_retry_after_restart(ctx, goal, start.reason)
                                .await?
                            {
                                // senpi#7449: the newest run ended on a provider error, so the goal waits out the
                                // backoff the failed run had earned instead of asking the provider again at once.
                            } else {
                                self.queue_limit_wait(
                                    ctx,
                                    goal,
                                    GoalContinuationPath::SessionStart,
                                    trailing.waiting_out_limit,
                                    None,
                                )
                                .await?;
                            }
                        }
                    }
                }
            }
            ExtensionEvent::AgentStart => {
                // senpi `reportPendingEnd`: the decided end reports before this run's own start clears it.
                self.report_pending_turn_end(ctx).await?;
                if self.pending.swap(false, Ordering::AcqRel) {
                    self.runtime
                        .monitor
                        .lock()
                        .map_err(failure)?
                        .note_continuation_started();
                }
            }
            ExtensionEvent::AgentEnd {
                messages,
                aborted,
                abort_source,
                will_retry,
            } => {
                let ended = maho_core::agent_abort_provenance::AgentEndEvent {
                    messages: messages.clone(),
                    aborted: aborted.unwrap_or(false),
                    abort_source: *abort_source,
                    will_retry: will_retry.unwrap_or(false),
                };
                if ended.aborted
                    && ended.abort_source == Some(maho_ext_api::AbortSource::User)
                    && crate::stop_pause::stop_hold_live(ctx)
                    && let Some(goal) = goal.filter(|goal| goal.status == GoalStatus::Paused)
                {
                    crate::stop_pause::mark_stop_paused(&self.api, &goal.id)?;
                }
                let agent_end_route =
                    crate::agent_end_continuation::goal_agent_end_route(goal, &ended);
                let eligible = agent_end_route
                    == crate::agent_end_continuation::GoalAgentEndRoute::AgentEnd
                    && should_queue_goal_continuation_after_agent_end(
                        goal,
                        ctx.has_pending_messages()?,
                        messages,
                    );
                // senpi d5c7a6d8b: a parked lanes monitor wait belongs to the idle state it was parked
                // in; a turn that ends in retry or without an eligible continuation must not leave it.
                if (!eligible || ended.will_retry)
                    && goal.is_some_and(|goal| goal.status == GoalStatus::Active)
                {
                    self.runtime
                        .monitor
                        .lock()
                        .map_err(failure)?
                        .cancel_suppressed_monitor_wait();
                }
                if eligible
                    && let Some(goal) = goal.filter(|goal| goal.status == GoalStatus::Active)
                {
                    let (sources, user, (tool_effect, human_input)) = {
                        let mut monitor = self.runtime.monitor.lock().map_err(failure)?;
                        (
                            monitor.has_active_wake_sources(),
                            monitor.ended_turn_was_user_initiated,
                            std::mem::take(&mut monitor.last_turn_progress),
                        )
                    };
                    let branch = ctx.session_manager.get_branch();
                    let todos = crate::todo_gate::branch_todos(&branch);
                    let open = todos
                        .iter()
                        .filter(|todo| maho_ext_todotools::todo_format::is_incomplete_todo(todo))
                        .count();
                    let signature = build_goal_continuation_signature(
                        goal,
                        open,
                        todos.len(),
                        &hash_assistant_text(&crate::lifecycle_helpers::last_assistant_text(
                            messages,
                        )),
                    );
                    // omo#10280: progress is a new tool effect, a todo change, or human input;
                    // varied narration still resets the consecutive streak but not the no-progress count.
                    let signature_changed = goal
                        .last_continuation_signature
                        .as_ref()
                        .is_some_and(|previous| previous != &signature);
                    let todo_progress = crate::continuation::has_goal_todo_progress(
                        goal.last_continuation_signature.as_deref(),
                        Some(&signature),
                    );
                    if todo_progress {
                        self.runtime
                            .monitor
                            .lock()
                            .map_err(failure)?
                            .reset_ask_user_wait_wakes();
                    }
                    let made_progress = tool_effect || human_input || todo_progress;
                    let reset = !user && (made_progress || signature_changed);
                    let refreshed = if reset {
                        crate::store::reset_continuation_streak_with_progress(
                            &(self.reference)(ctx),
                            human_input,
                            made_progress,
                        )
                        .await
                        .map_err(failure)?
                    } else {
                        None
                    };
                    let goal = refreshed.as_ref().unwrap_or(goal);
                    if user {
                        let mut monitor = self.runtime.monitor.lock().map_err(failure)?;
                        // A person's turn cancels the parked lanes monitor wait like any other wait.
                        monitor.cancel_suppressed_monitor_wait();
                        monitor.ended_turn_was_user_initiated = false;
                        // A turn the person started keeps the user grace even with a live wake source; the grace
                        // parks on the source only when it fires (`take_due_continuation`) (senpi#5160, keeps #4050).
                        monitor.arm_timer(
                            crate::wait_progress::GoalWaitKind::UserGrace,
                            10000.0,
                            10000.0,
                            false,
                            (self.now)(),
                        );
                    } else if sources {
                        self.backstop(ctx, goal, None).await?;
                        // The turn's messages follow the wait's own entry, so a restart would no longer find it
                        // (senpi dbe3480ea).
                        self.record_parked_wait(goal)?;
                    } else {
                        self.queue(ctx, goal, GoalContinuationPath::Immediate)
                            .await?;
                    }
                }
                let sources = self
                    .runtime
                    .monitor
                    .lock()
                    .map_err(failure)?
                    .live_wake_sources();
                // PERF-DIVERGENCE(goal/todo-owed-backstop.ts, goal/turn-end-liveness-report.ts):
                // upstream reads the branch separately for the backstop, the deadline-stop check,
                // the open-todo count and the repeated-stall check; this port reads once here, and
                // only the newest part of the branch those checks look at (`agent_end_branch`).
                // Nothing between those reads appends to the session synchronously: the backstop
                // reminder is a trigger-turn follow-up that is queued or spawned, never appended
                // inline, and entries the liveness event may add are skipped by the stall scan.
                // The todo state is read only when the backstop or the open-todo count uses it:
                // the count only without an active goal, the backstop only past its early reasons.
                let todo_state = goal.is_none_or(|goal| goal.status != GoalStatus::Active)
                    || crate::todo_owed_backstop::suppressed_before_todo_state(ctx, &ended)
                        .is_none();
                let todo_free_through = self.todo_free_through.lock().map_err(failure)?.clone();
                let (branch, todo_free_through) = agent_end_branch(
                    ctx.session_manager.as_ref(),
                    todo_state,
                    todo_free_through.as_deref(),
                );
                *self.todo_free_through.lock().map_err(failure)? = todo_free_through;
                let outcome = self
                    .todo_backstop
                    .lock()
                    .map_err(failure)?
                    .after_agent_end(
                        &self.api,
                        ctx,
                        (&ended, &branch),
                        goal,
                        (self.pending.load(Ordering::Acquire), &sources),
                        ctx.todo_turn_end_backstop_enabled()?,
                    )?;
                let deadline_stop = crate::turn_end_liveness_report::deadline_stop_pending(&branch);
                if deadline_stop {
                    self.runtime
                        .monitor
                        .lock()
                        .map_err(failure)?
                        .cancel_suppressed_monitor_wait();
                }
                let continuation_pending = self.pending.load(Ordering::Acquire);
                // An agent_end prediction can still be cancelled or refused. The host decides whether a queued
                // input or retry actually continues the run after these handlers return (senpi#3900).
                let defer_report = ended.will_retry
                    || (ctx.has_pending_messages()?
                        && !continuation_pending
                        && outcome != "delivered");
                *self
                    .last_agent_end
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ended.clone());
                *self
                    .last_todo_outcome
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(outcome.clone());
                if defer_report {
                    *self.pending_report.lock().map_err(failure)? = Some(PendingTurnEndReport {
                        goal: goal.cloned(),
                        todo_outcome: Some(outcome),
                        deadline_stop,
                        continuation_pending,
                    });
                } else {
                    // Reported now: a report left pending from an earlier turn would mix with this
                    // turn's agent_end when a later AgentStart/AgentSettled consumed it.
                    *self.pending_report.lock().map_err(failure)? = None;
                    let continuation = ctx.last_agent_end_continuation()?;
                    let input = crate::turn_end_liveness_report::collect_turn_end_liveness_input(
                        ctx,
                        (&ended, &branch, continuation),
                        goal,
                        Some(&outcome),
                        (deadline_stop, continuation_pending),
                        &*self.runtime.monitor.lock().map_err(failure)?,
                        (self.now)() as i64,
                    )?;
                    crate::turn_end_liveness_report::report_turn_end_liveness(
                        &self.api, ctx, &input, &branch,
                    );
                    if let Some(service) = self.neutral_lifecycle.lock().map_err(failure)?.as_ref()
                    {
                        service.turn_end(serde_json::to_value(&input).map_err(failure)?);
                    }
                    *self.last_facts.lock().map_err(failure)? =
                        Some(crate::lifecycle_facts::GoalLifecycleFacts {
                            goal: goal.cloned(),
                            input: Some(input),
                            todo_outcome: Some(outcome),
                        });
                }
                self.lifecycle.goal_lifecycle_changed(goal);
            }
            ExtensionEvent::HeldWakesReleased { sources } => {
                if let Some(goal) = goal.filter(|goal| {
                    goal.status == GoalStatus::Active
                        && crate::stop_pause::paused_by_stop(ctx, &goal.id)
                }) {
                    crate::stop_pause::mark_stop_resumed(&self.api, &goal.id)?;
                    self.queue_released_wake(ctx, goal).await?;
                    return self.reconcile(ctx).await;
                }
                if !sources.contains_key("goal") {
                    return Ok(());
                }
                let current = crate::store::read_goal(&(self.reference)(ctx)).map_err(failure)?;
                let Some(goal) = current.filter(|goal| goal.status == GoalStatus::Active) else {
                    return Ok(());
                };
                self.runtime
                    .monitor
                    .lock()
                    .map_err(failure)?
                    .note_continuation_started();
                self.queue_released_wake(ctx, &goal).await?;
            }
            ExtensionEvent::AgentSettled { fallback_exhausted } => {
                // senpi `reportPendingEnd`: a settled end with a decided continuation reports here (senpi#3900).
                self.report_pending_turn_end(ctx).await?;
                // A wait that came due while the session was busy retries here, once the run is idle (senpi#4050).
                let due = {
                    let mut monitor = self.runtime.monitor.lock().map_err(failure)?;
                    monitor.take_due_continuation((self.now)(), true, false)
                };
                settled_due = due;
                // A provider failure backs off into an armed `providerRetry` timer instead of
                // sealing the turn; `reconcile` below arms it and its delivery queues the recovery.
                // A run whose fallback ladder ran out parks on its reset the same way (senpi#3709).
                let (recovery, parked) = {
                    let mut monitor = self.runtime.monitor.lock().map_err(failure)?;
                    let recovery = monitor.after_agent_settled((self.now)(), *fallback_exhausted);
                    (recovery, monitor.take_limit_wait_parked())
                };
                if let Some(goal_id) = parked {
                    self.announce_limit_wait_parked(ctx, &goal_id);
                }
                if let Some((path, recovery)) = recovery {
                    self.queue(ctx, &recovery.goal, path).await?;
                }
            }
            ExtensionEvent::InputDisposition {
                disposition:
                    maho_ext_api::InputDisposition::Started | maho_ext_api::InputDisposition::Queued,
                ..
            } => {
                self.todo_backstop.lock().map_err(failure)?.reset_chain();
                self.pending.store(false, Ordering::Release);
            }
            ExtensionEvent::SessionAbort { abort_source, .. } => {
                // An abort cancels the parked wait before the rest of this handling can yield (senpi#4050).
                self.runtime.monitor.lock().map_err(failure)?.cancel_wait();
                // senpi#6194: a host shutdown is not a user Stop; it must not mark the goal stop-paused.
                if *abort_source != Some(maho_ext_api::AbortSource::System)
                    && let Some(goal) = goal.filter(|goal| goal.status == GoalStatus::Paused)
                    && crate::stop_pause::stop_hold_live(ctx)
                {
                    crate::stop_pause::mark_stop_paused(&self.api, &goal.id)?;
                }
                self.pending.store(false, Ordering::Release);
            }
            ExtensionEvent::SessionShutdown(_) => {
                self.lifecycle.retire();
                *self.pending_report.lock().map_err(failure)? = None;
                self.neutral_lifecycle.lock().map_err(failure)?.take();
                *self.last_facts.lock().map_err(failure)? = None;
                *self.todo_free_through.lock().map_err(failure)? = None;
                *self
                    .last_agent_end
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                *self
                    .last_todo_outcome
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                self.pending.store(false, Ordering::Release);
                self.subscriptions.lock().map_err(failure)?.clear();
                *self.context.lock().map_err(failure)? = None;
                self.timer.lock().await.cancel().await?;
                self.wait.lock().await.stop().await?;
                return Ok(());
            }
            _ => {}
        }
        if let Some(due) = settled_due.take() {
            // The wait that came due while busy is delivered the way the timer delivers it: the monitor resume
            // is published and a monitor wake is noted as admitted before the queue, so the reply that follows
            // awaits the wake instead of counting as an idle no-progress reply (`record_idle_reply`).
            let sources = self
                .runtime
                .monitor
                .lock()
                .map_err(failure)?
                .wake_source_snapshot();
            crate::monitor_continuation::publish_monitor_resume(&self.api, &due, &sources)?;
            if due.path == crate::continuation::GoalContinuationPath::MonitorDelayed {
                self.runtime
                    .monitor
                    .lock()
                    .map_err(failure)?
                    .note_monitor_wake_admitted();
            }
            let limit_wait = Self::is_provider_recovery_limit_wait(ctx, due.path);
            let goal = due.goal.clone();
            self.queue_limit_wait(
                ctx,
                &goal,
                due.path,
                limit_wait,
                due.wait_look.then_some(due.delay_ms),
            )
            .await?;
        }
        self.reconcile(ctx).await
    }
}
fn failure(error: impl std::fmt::Display) -> ExtensionFailure {
    ExtensionFailure::new(error.to_string())
}
/// Runs the reconcile after a restored wait's report grace expired. Boxed so the reconcile future's
/// `Send` check does not depend on the callback's own future (senpi dbe3480ea).
fn reconcile_after_report_grace(
    owner: Arc<GoalDelivery>,
    ctx: ExtensionContext,
) -> ExtensionFuture<'static, ()> {
    Box::pin(async move {
        owner.reconcile(&ctx).await?;
        Ok(())
    })
}
/// The newest part of the branch the `agent_end` checks read: back to the newest user message,
/// where the deadline-stop and repeated-stall scans stop, and, with `todo_state`, back to the
/// newest entry holding a non-empty todo state, which is the state the backstop and the open-todo
/// count parse (`todo_gate::entry_sets_todo_state`), or back to `todo_free_through`, an entry up to
/// which the branch holds no such state, whichever comes first. Without either bound it is the
/// whole branch. Without `todo_state` the suffix may miss the todo state, so the backstop must
/// return one of its early reasons and the open-todo count must go unused.
///
/// Also returns the entry to pass as `todo_free_through` next time: the leaf when no non-empty
/// todo state lies on the branch, else the one passed in. A claim about the path up to an entry
/// stays true while that path is unchanged: entries are immutable and appends only add newer
/// ones. The path changes only when a compaction trims the mirror (it re-parents the retained
/// entries), which appends the compaction entry at the leaf, so a claim older than a walked
/// `compaction` entry is ignored; a later move off that compaction's subtree is a tree navigation
/// or a session replacement, which clear the claim (`SessionTree`, `SessionStart`).
fn agent_end_branch(
    session_manager: &dyn maho_ext_api::SessionManager,
    todo_state: bool,
    todo_free_through: Option<&str>,
) -> (Vec<maho_ext_api::SessionEntry>, Option<String>) {
    let mut user_message = false;
    let mut todo_found = false;
    let mut todo_free = false;
    let mut compaction = false;
    let (len, tail) = session_manager.get_branch_tail(0, &mut |data: &serde_json::Value| {
        let kind = data["type"].as_str().unwrap_or_default();
        if !todo_found && !todo_free {
            if !compaction && todo_free_through.is_some_and(|id| data["id"] == id) {
                todo_free = true;
            } else {
                todo_found = crate::todo_gate::entry_sets_todo_state(kind, data);
                compaction = compaction || kind == "compaction";
            }
        }
        if !user_message {
            user_message = kind == "message" && data["message"]["role"] == "user";
        }
        user_message && (!todo_state || todo_found || todo_free)
    });
    let todo_free_through = if !todo_found && (todo_free || tail.len() == len) {
        tail.last()
            .and_then(|entry| entry.data["id"].as_str())
            .map(str::to_owned)
    } else {
        todo_free_through.map(str::to_owned)
    };
    (tail, todo_free_through)
}
#[cfg(test)]
mod tests {
    use super::*;
    struct Capture {
        messages: Mutex<Vec<maho_ext_api::CustomMessage>>,
        entries: Mutex<Vec<(String, Option<serde_json::Value>)>>,
        /// Signalled after every queued continuation, so a paused-clock test waits on the event
        /// instead of polling `messages` (a busy poll keeps the runtime non-idle and freezes the
        /// paused clock forever).
        sent: tokio::sync::Notify,
    }
    impl Capture {
        fn new() -> Self {
            Self {
                messages: Mutex::new(Vec::new()),
                entries: Mutex::new(Vec::new()),
                sent: tokio::sync::Notify::new(),
            }
        }
    }
    impl maho_ext_api::ExtensionActions for Capture {
        fn send_message(
            &self,
            message: maho_ext_api::CustomMessage,
            _: maho_ext_api::SendMessageOptions,
        ) -> Result<(), ExtensionFailure> {
            self.messages.lock().unwrap().push(message);
            self.sent.notify_one();
            Ok(())
        }
        fn send_user_message(
            &self,
            _: maho_ext_api::UserMessageContent,
            _: maho_ext_api::SendUserMessageOptions,
        ) -> Result<(), ExtensionFailure> {
            panic!("unexpected user message")
        }
        fn append_entry(
            &self,
            custom_type: &str,
            data: Option<serde_json::Value>,
        ) -> Result<(), ExtensionFailure> {
            self.entries
                .lock()
                .unwrap()
                .push((custom_type.into(), data));
            Ok(())
        }
        fn get_all_tools(&self) -> Result<Vec<maho_ext_api::ToolInfo>, ExtensionFailure> {
            Ok(Vec::new())
        }
    }
    /// Serves a fixed branch to the context and counts its `get_branch()` reads.
    struct CountingBranch {
        entries: Vec<maho_ext_api::SessionEntry>,
        reads: std::sync::atomic::AtomicUsize,
        actions: Arc<dyn maho_ext_api::ExtensionContextActions>,
    }
    impl CountingBranch {
        fn new(
            entries: Vec<maho_ext_api::SessionEntry>,
            actions: Arc<dyn maho_ext_api::ExtensionContextActions>,
        ) -> Arc<Self> {
            Arc::new(Self {
                entries,
                reads: Default::default(),
                actions,
            })
        }
        fn reads(&self) -> usize {
            self.reads.load(Ordering::SeqCst)
        }
    }
    impl maho_ext_api::ToolSessionManager for CountingBranch {
        fn session_id(&self) -> &str {
            "backstop"
        }
        fn session_file(&self) -> Option<&std::path::Path> {
            None
        }
    }
    impl maho_ext_api::SessionManager for CountingBranch {
        fn get_entries(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.entries.clone()
        }
        fn get_branch(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.entries.clone()
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
        fn extension_context_actions(&self) -> Option<&dyn maho_ext_api::ExtensionContextActions> {
            Some(self.actions.as_ref())
        }
    }
    fn todo_entry(remaining: bool) -> maho_ext_api::SessionEntry {
        maho_ext_api::SessionEntry {
            id: "todo".into(),
            parent_id: None,
            timestamp: String::new(),
            kind: "message".into(),
            data: serde_json::json!({"message":{"role":"toolResult","toolName":"todo","details":{"op":"init","phases":[{"name":"Build","tasks":[{"content":"Write parser","status":if remaining {"in_progress"}else{"completed"}},{"content":"Wire parser","status":"pending"}]}],"storage":"memory"}}}),
        }
    }
    #[tokio::test]
    async fn a_paused_or_blocked_goal_suppresses_the_todo_reminder() {
        use maho_ext_api::*;
        let mut ctx = crate::test_context::context();
        // `has_pending_messages` reads the bound session's context actions.
        let _session = crate::test_context::bind_session(&mut ctx);
        let todos = vec![todo_entry(true)];
        let capture = Arc::new(Capture::new());
        let transport = ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let event = maho_core::agent_abort_provenance::AgentEndEvent {
            messages: vec![maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::Assistant(std::sync::Arc::new(
                    maho_ai::providers::faux::faux_assistant_message(
                        "Continuing parser work.",
                        Default::default(),
                    ),
                )),
            )],
            aborted: false,
            abort_source: None,
            will_retry: false,
        };
        let goal = |status: crate::types::GoalStatus, stopped: Option<u64>| {
            serde_json::from_value::<crate::types::Goal>(serde_json::json!({
                "id": "g",
                "threadId": "s",
                "objective": "work",
                "status": status,
                "continuationStoppedAt": stopped,
                "tokensUsed": 0,
                "timeUsedSeconds": 0,
                "createdAt": 0,
                "updatedAt": 0
            }))
            .expect("goal")
        };
        for (status, stopped) in [
            (crate::types::GoalStatus::Paused, None),
            (crate::types::GoalStatus::Blocked, None),
            (crate::types::GoalStatus::Active, Some(1)),
        ] {
            let outcome = crate::todo_owed_backstop::TodoOwedBackstop::default()
                .after_agent_end(
                    &api,
                    &ctx,
                    (&event, &todos),
                    Some(&goal(status, stopped)),
                    (false, &[]),
                    true,
                )
                .unwrap();
            assert_eq!(outcome, "goal-stopped", "{status:?}");
            assert!(
                capture.messages.lock().unwrap().is_empty(),
                "no todo reminder is sent for a stopped goal: {status:?}"
            );
        }
        // An on-duty active goal is a live reason to wait, not a stop.
        let outcome = crate::todo_owed_backstop::TodoOwedBackstop::default()
            .after_agent_end(
                &api,
                &ctx,
                (&event, &todos),
                Some(&goal(crate::types::GoalStatus::Active, None)),
                (false, &[]),
                true,
            )
            .unwrap();
        assert_eq!(outcome, "waiting");
        assert!(capture.messages.lock().unwrap().is_empty());
    }
    #[tokio::test]
    async fn backstop_real_branch_delivers_caps_and_resets_on_progress() {
        use maho_ext_api::*;
        let mut ctx = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut ctx);
        // The context serves an empty branch: every verdict below comes from the branch passed in,
        // and the backstop never reads the session's own.
        let branch = CountingBranch::new(Vec::new(), session.extension_context_actions());
        ctx.session_manager = branch.clone();
        let mut todos = vec![todo_entry(true)];
        let capture = Arc::new(Capture::new());
        let transport = ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let event = maho_core::agent_abort_provenance::AgentEndEvent {
            messages: vec![maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::Assistant(std::sync::Arc::new(
                    maho_ai::providers::faux::faux_assistant_message(
                        "Continuing parser work.",
                        Default::default(),
                    ),
                )),
            )],
            aborted: false,
            abort_source: None,
            will_retry: false,
        };
        let mut backstop = crate::todo_owed_backstop::TodoOwedBackstop::default();
        assert_eq!(
            backstop
                .after_agent_end(
                    &api,
                    &ctx,
                    (&event, &todos),
                    None,
                    (false, &["child".into()]),
                    true
                )
                .unwrap(),
            "waiting"
        );
        assert!(capture.messages.lock().unwrap().is_empty());
        for expected in ["delivered", "delivered", "capped", "cap"] {
            assert_eq!(
                backstop
                    .after_agent_end(&api, &ctx, (&event, &todos), None, (false, &[]), true)
                    .unwrap(),
                expected
            );
        }
        assert_eq!(capture.messages.lock().unwrap().len(), 2);
        todos[0] = todo_entry(false);
        assert_eq!(
            backstop
                .after_agent_end(&api, &ctx, (&event, &todos), None, (false, &[]), true)
                .unwrap(),
            "delivered"
        );
        assert_eq!(capture.messages.lock().unwrap().len(), 3);
        backstop.reset_chain();
        assert_eq!(
            backstop
                .after_agent_end(&api, &ctx, (&event, &todos), None, (false, &[]), false)
                .unwrap(),
            "disabled"
        );
        let mut aborted = event.clone();
        aborted.aborted = true;
        assert_eq!(
            backstop
                .after_agent_end(&api, &ctx, (&aborted, &todos), None, (false, &[]), true)
                .unwrap(),
            "not-clean"
        );
        let mut question = event.clone();
        question.messages = vec![maho_agent::types::AgentMessage::Llm(
            maho_ai::types::Message::Assistant(std::sync::Arc::new(
                maho_ai::providers::faux::faux_assistant_message(
                    "Which parser?",
                    Default::default(),
                ),
            )),
        )];
        assert_eq!(
            backstop
                .after_agent_end(&api, &ctx, (&question, &todos), None, (false, &[]), true)
                .unwrap(),
            "question"
        );
        ctx.mode = ExtensionMode::Print;
        assert_eq!(
            backstop
                .after_agent_end(&api, &ctx, (&event, &todos), None, (false, &[]), true)
                .unwrap(),
            "non-interactive"
        );
        ctx.mode = ExtensionMode::Tui;
        todos.clear();
        assert_eq!(
            backstop
                .after_agent_end(&api, &ctx, (&event, &todos), None, (false, &[]), true)
                .unwrap(),
            "no-open-tasks"
        );
        assert_eq!(branch.reads(), 0);
        session.dispose().await;
    }
    /// One `agent_end` reads the branch once and hands that read to the backstop and the liveness
    /// report.
    #[tokio::test]
    async fn agent_end_reads_the_branch_once() {
        use maho_ext_api::*;
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = crate::test_context::context();
        ctx.cwd = dir.path().into();
        ctx.agent_dir = dir.path().join("agent");
        let session = crate::test_context::bind_session(&mut ctx);
        ctx.goal_store_file = Some(dir.path().join("goal.json"));
        let branch =
            CountingBranch::new(vec![todo_entry(true)], session.extension_context_actions());
        ctx.session_manager = branch.clone();
        let reference_dir = dir.path().to_path_buf();
        let reference: crate::accounting_hooks::GoalStoreReference =
            Arc::new(move |_| crate::types::GoalStoreRef {
                base_dir: reference_dir.clone(),
                thread_id: "delivery-test".into(),
            });
        let runtime = Arc::new(GoalRuntime::new(reference.clone(), Arc::new(|| 1000.0)));
        let capture = Arc::new(Capture::new());
        let transport = ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", dir.path().into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let delivery = Arc::new(GoalDelivery::new(
            runtime,
            reference,
            Arc::new(|| 1000.0),
            &api,
        ));
        delivery
            .event(
                &ExtensionEvent::AgentEnd {
                    messages: vec![maho_agent::types::AgentMessage::Llm(
                        maho_ai::types::Message::Assistant(Arc::new(
                            maho_ai::providers::faux::faux_assistant_message(
                                "Continuing parser work.",
                                Default::default(),
                            ),
                        )),
                    )],
                    aborted: Some(false),
                    abort_source: None,
                    will_retry: Some(false),
                },
                &ctx,
                None,
            )
            .await
            .unwrap();
        assert_eq!(branch.reads(), 1);
        // The backstop judged the open todo of that one read and queued its reminder.
        assert_eq!(
            delivery.last_todo_outcome.lock().unwrap().as_deref(),
            Some("delivered")
        );
        assert_eq!(capture.messages.lock().unwrap().len(), 1);
        delivery
            .event(
                &ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                    closed: false,
                    reason: SessionReason::Quit,
                    target_session_file: None,
                    signal: None,
                }),
                &ctx,
                None,
            )
            .await
            .unwrap();
        session.dispose().await;
    }
    /// An `agent_end` over a branch without todo state remembers its leaf as todo-free, and a tree
    /// move forgets it.
    #[tokio::test]
    async fn agent_end_remembers_a_todo_free_leaf_until_the_tree_moves() {
        use maho_ext_api::*;
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = crate::test_context::context();
        ctx.cwd = dir.path().into();
        ctx.agent_dir = dir.path().join("agent");
        let session = crate::test_context::bind_session(&mut ctx);
        ctx.goal_store_file = Some(dir.path().join("goal.json"));
        let branch = CountingBranch::new(
            branch_of(&agent_end_branch_pool(), &[0, 1]),
            session.extension_context_actions(),
        );
        ctx.session_manager = branch.clone();
        let reference_dir = dir.path().to_path_buf();
        let reference: crate::accounting_hooks::GoalStoreReference =
            Arc::new(move |_| crate::types::GoalStoreRef {
                base_dir: reference_dir.clone(),
                thread_id: "delivery-test".into(),
            });
        let runtime = Arc::new(GoalRuntime::new(reference.clone(), Arc::new(|| 1000.0)));
        let capture = Arc::new(Capture::new());
        let transport = ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", dir.path().into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let delivery = Arc::new(GoalDelivery::new(
            runtime,
            reference,
            Arc::new(|| 1000.0),
            &api,
        ));
        delivery
            .event(
                &ExtensionEvent::AgentEnd {
                    messages: vec![maho_agent::types::AgentMessage::Llm(
                        maho_ai::types::Message::Assistant(Arc::new(
                            maho_ai::providers::faux::faux_assistant_message(
                                "Continuing parser work.",
                                Default::default(),
                            ),
                        )),
                    )],
                    aborted: Some(false),
                    abort_source: None,
                    will_retry: Some(false),
                },
                &ctx,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            delivery.last_todo_outcome.lock().unwrap().as_deref(),
            Some("no-open-tasks")
        );
        assert_eq!(
            delivery.todo_free_through.lock().unwrap().as_deref(),
            Some("1")
        );
        delivery
            .event(
                &ExtensionEvent::SessionTree {
                    new_leaf_id: None,
                    old_leaf_id: None,
                    summary_entry: None,
                    from_extension: None,
                },
                &ctx,
                None,
            )
            .await
            .unwrap();
        assert_eq!(*delivery.todo_free_through.lock().unwrap(), None);
        delivery
            .event(
                &ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                    closed: false,
                    reason: SessionReason::Quit,
                    target_session_file: None,
                    signal: None,
                }),
                &ctx,
                None,
            )
            .await
            .unwrap();
        session.dispose().await;
    }
    struct FixedBranch(Vec<maho_ext_api::SessionEntry>);
    impl maho_ext_api::ToolSessionManager for FixedBranch {
        fn session_id(&self) -> &str {
            "s"
        }
        fn session_file(&self) -> Option<&std::path::Path> {
            None
        }
    }
    impl maho_ext_api::SessionManager for FixedBranch {
        fn get_entries(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.0.clone()
        }
        fn get_branch(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.0.clone()
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }
    /// A branch entry whose kind and id are its payload's `type` and `id`, as the session hosts build
    /// it.
    fn branch_entry(index: usize, mut data: serde_json::Value) -> maho_ext_api::SessionEntry {
        data["id"] = index.to_string().into();
        maho_ext_api::SessionEntry {
            id: index.to_string(),
            parent_id: None,
            timestamp: String::new(),
            kind: data["type"].as_str().unwrap_or_default().to_owned(),
            data,
        }
    }
    fn branch_of(pool: &[serde_json::Value], picks: &[usize]) -> Vec<maho_ext_api::SessionEntry> {
        picks
            .iter()
            .enumerate()
            .map(|(index, &pick)| branch_entry(index, pool[pick].clone()))
            .collect()
    }
    fn stalled_verdict() -> crate::turn_end_liveness::TurnEndLivenessVerdict {
        crate::turn_end_liveness::TurnEndLivenessVerdict::Stalled {
            reason: "open-work".into(),
            retry_at_ms: None,
            abort_source: None,
        }
    }
    /// Every check of the agent_end handler gives the same answer on `tail` as on the whole branch.
    fn assert_matches_whole_branch(
        tail: &[maho_ext_api::SessionEntry],
        full: &[maho_ext_api::SessionEntry],
        todo_state: bool,
        label: &str,
    ) {
        let stalled = stalled_verdict();
        assert_eq!(tail, &full[full.len() - tail.len()..], "{label}");
        assert_eq!(
            crate::turn_end_liveness_report::deadline_stop_pending(tail),
            crate::turn_end_liveness_report::deadline_stop_pending(full),
            "{label}"
        );
        assert_eq!(
            crate::turn_end_liveness::repeats_last_stall(tail, &stalled),
            crate::turn_end_liveness::repeats_last_stall(full, &stalled),
            "{label}"
        );
        if todo_state {
            assert_eq!(
                crate::todo_gate::branch_todo_state(tail),
                crate::todo_gate::branch_todo_state(full),
                "{label}"
            );
        }
    }
    /// 0 user, 1 assistant, 2 open todos, 3 completed todos, 4 empty todo state, 5 malformed todo
    /// result, 6 deadline stop, 7 stall record for `stalled_verdict()`, 8 compaction.
    fn agent_end_branch_pool() -> [serde_json::Value; 9] {
        let todo_state = maho_ext_todotools::todo_types::TODO_STATE_ENTRY_TYPE;
        [
            serde_json::json!({"type":"message","message":{"role":"user","content":"go"}}),
            serde_json::json!({"type":"message","message":{"role":"assistant","content":[]}}),
            serde_json::json!({"type":"message","message":{"role":"toolResult","toolName":"todo","details":{
                "op":"init","storage":"memory","phases":[{"name":"Build","tasks":[
                    {"content":"Write parser","status":"in_progress"},
                    {"content":"Wire parser","status":"pending"}]}]}}}),
            serde_json::json!({"type":"custom","customType":todo_state,"data":{"schema":"v2",
                "phases":[{"name":"Build","tasks":[{"content":"Write parser","status":"completed"}]}]}}),
            serde_json::json!({"type":"custom","customType":todo_state,"data":{"schema":"v2","phases":[]}}),
            serde_json::json!({"type":"message","message":{"role":"toolResult","toolName":"todo","details":"nope"}}),
            serde_json::json!({"type":"custom","customType":"deadline-stop",
                "data":{"kind":"inactivity","limitMs":1,"elapsedMs":2,"at":3}}),
            serde_json::json!({"type":"custom",
                "customType":crate::turn_end_liveness::TURN_END_LIVENESS_ENTRY_TYPE,
                "data":{"verdict":stalled_verdict()}}),
            serde_json::json!({"type":"compaction","summary":"digest","firstKeptEntryId":"0"}),
        ]
    }
    fn sets_todo_state(entry: &maho_ext_api::SessionEntry) -> bool {
        crate::todo_gate::entry_sets_todo_state(&entry.kind, &entry.data)
    }
    #[test]
    fn agent_end_branch_gives_every_check_the_whole_branch_result() {
        let pool = agent_end_branch_pool();
        // Every branch of up to four entries drawn from the pool.
        let mut picks = vec![Vec::new()];
        let mut frontier: Vec<Vec<usize>> = vec![Vec::new()];
        for _ in 0..4 {
            frontier = frontier
                .iter()
                .flat_map(|prefix| {
                    (0..pool.len()).map(move |next| {
                        let mut picked = prefix.clone();
                        picked.push(next);
                        picked
                    })
                })
                .collect();
            picks.extend(frontier.iter().cloned());
        }
        for picked in &picks {
            let full = branch_of(&pool, picked);
            let manager = FixedBranch(full.clone());
            let todo_free = !full.iter().any(sets_todo_state);
            // No claim, and a claim at every entry: a true one (no todo state up to it) or a stale
            // one that a newer compaction entry voids. A stale claim with no newer compaction
            // cannot arise (see agent_end_branch).
            let claims = std::iter::once(None).chain((0..full.len()).filter_map(|at| {
                let true_claim = !full[..=at].iter().any(sets_todo_state);
                let voided = full[at + 1..]
                    .iter()
                    .any(|entry| entry.kind == "compaction");
                (true_claim || voided).then(|| Some(full[at].id.clone()))
            }));
            for claim in claims {
                for todo_state in [false, true] {
                    let label = format!("{picked:?} claim {claim:?} todo_state {todo_state}");
                    let (tail, next) = agent_end_branch(&manager, todo_state, claim.as_deref());
                    assert_matches_whole_branch(&tail, &full, todo_state, &label);
                    // The claim handed back is the one passed in or a true one for the leaf.
                    assert!(
                        next == claim
                            || (todo_free && next.as_deref() == full.last().map(|e| e.id.as_str())),
                        "{label}: {next:?}"
                    );
                }
            }
        }
        // The tail stops at the newest user message, or at the todo state when that is older.
        let manager = FixedBranch(branch_of(&pool, &[0, 2, 0, 1]));
        assert_eq!(agent_end_branch(&manager, false, None).0.len(), 2);
        assert_eq!(agent_end_branch(&manager, true, None).0.len(), 3);
        // Without a todo state and a claim the whole branch is read once, and the claim then
        // bounds the tail at the old leaf.
        let manager = FixedBranch(branch_of(&pool, &[0, 1, 0, 1]));
        assert_eq!(agent_end_branch(&manager, false, None).0.len(), 2);
        assert_eq!(
            agent_end_branch(&manager, true, None),
            (manager.0.clone(), Some("3".to_owned()))
        );
        assert_eq!(agent_end_branch(&manager, true, Some("1")).0.len(), 3);
        // A compaction newer than the claim voids it.
        let manager = FixedBranch(branch_of(&pool, &[0, 1, 8, 0, 1]));
        assert_eq!(agent_end_branch(&manager, true, Some("1")).0.len(), 5);
    }
    /// A host-like manager that materializes an entry only when the tail walk reaches it, and
    /// counts those materializations.
    struct MaterializingBranch {
        entries: Vec<maho_ext_api::SessionEntry>,
        materialized: std::sync::atomic::AtomicUsize,
    }
    impl maho_ext_api::ToolSessionManager for MaterializingBranch {
        fn session_id(&self) -> &str {
            "s"
        }
        fn session_file(&self) -> Option<&std::path::Path> {
            None
        }
    }
    impl maho_ext_api::SessionManager for MaterializingBranch {
        fn get_entries(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.get_branch()
        }
        fn get_branch(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.materialized
                .fetch_add(self.entries.len(), Ordering::Relaxed);
            self.entries.clone()
        }
        fn get_branch_tail(
            &self,
            min_entries: usize,
            satisfied: &mut dyn FnMut(&serde_json::Value) -> bool,
        ) -> (usize, Vec<maho_ext_api::SessionEntry>) {
            let len = self.entries.len();
            let mut start = len;
            let mut done = false;
            while start > 0 && (len - start < min_entries || !done) {
                start -= 1;
                self.materialized.fetch_add(1, Ordering::Relaxed);
                if !done {
                    done = satisfied(&self.entries[start].data);
                }
            }
            (len, self.entries[start..].to_vec())
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }
    #[test]
    fn agent_end_branch_without_todo_state_reads_only_the_new_turn_after_the_first() {
        let pool = agent_end_branch_pool();
        // Twenty turns of user and assistant messages, no todo state anywhere.
        let earlier: Vec<usize> = [0, 1].repeat(20);
        let first = MaterializingBranch {
            entries: branch_of(&pool, &earlier),
            materialized: Default::default(),
        };
        let (tail, claim) = agent_end_branch(&first, true, None);
        assert_matches_whole_branch(&tail, &first.entries, true, "first turn");
        assert_eq!(first.materialized.load(Ordering::Relaxed), 40);
        assert_eq!(claim.as_deref(), Some("39"));
        // The next turn appends a user message and two assistant messages.
        let next = MaterializingBranch {
            entries: branch_of(&pool, &[earlier.as_slice(), &[0, 1, 1]].concat()),
            materialized: Default::default(),
        };
        let (tail, claim) = agent_end_branch(&next, true, claim.as_deref());
        assert_matches_whole_branch(&tail, &next.entries, true, "next turn");
        // The new turn and the old leaf; nothing older is materialized.
        assert_eq!(tail.len(), 4);
        assert_eq!(next.materialized.load(Ordering::Relaxed), 4);
        assert_eq!(claim.as_deref(), Some("42"));
    }
    /// The goal extension's view of a real session, built like the session hosts build it.
    struct HostBranch<'a>(&'a maho_core::agent_session::AgentSession);
    fn host_entry(data: serde_json::Value) -> maho_ext_api::SessionEntry {
        maho_ext_api::SessionEntry {
            id: data["id"].as_str().unwrap_or_default().to_owned(),
            parent_id: data["parentId"].as_str().map(str::to_owned),
            timestamp: data["timestamp"].as_str().unwrap_or_default().to_owned(),
            kind: data["type"].as_str().unwrap_or_default().to_owned(),
            data,
        }
    }
    impl maho_ext_api::ToolSessionManager for HostBranch<'_> {
        fn session_id(&self) -> &str {
            "s"
        }
        fn session_file(&self) -> Option<&std::path::Path> {
            None
        }
    }
    impl maho_ext_api::SessionManager for HostBranch<'_> {
        fn get_entries(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.0
                .with_session_manager(|manager| manager.entries())
                .into_iter()
                .map(host_entry)
                .collect()
        }
        fn get_branch(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.0
                .with_session_manager(|manager| manager.current_branch())
                .into_iter()
                .map(host_entry)
                .collect()
        }
        fn get_branch_tail(
            &self,
            min_entries: usize,
            satisfied: &mut dyn FnMut(&serde_json::Value) -> bool,
        ) -> (usize, Vec<maho_ext_api::SessionEntry>) {
            let (len, tail) = self.0.with_session_manager(|manager| {
                manager.current_branch_tail(min_entries, satisfied)
            });
            (len, tail.into_iter().map(host_entry).collect())
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }
    #[tokio::test]
    async fn agent_end_branch_reads_a_tokenized_todo_payload_like_the_whole_branch() {
        let mut ctx = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut ctx);
        let task = "x".repeat(40 * 1024);
        session.with_session_manager_mut(|manager| {
            manager.append_message(serde_json::json!({"role":"user","content":"go","timestamp":1}));
            manager.append_message(serde_json::json!({"role":"toolResult","toolCallId":"c1",
                "toolName":"todo","content":[],"isError":false,"timestamp":2,"details":{
                    "op":"init","storage":"memory","phases":[{"name":"Build","tasks":[
                        {"content":task,"status":"pending"}]}]}}));
            for n in 0..5 {
                manager.append_message(
                    serde_json::json!({"role":"user","content":"more","timestamp":3 + n}),
                );
                manager.append_message(
                    serde_json::json!({"role":"assistant","content":[],"timestamp":3 + n}),
                );
            }
        });
        // The resident form holds the large task text as a token.
        let tokenized = session.with_session_manager(|manager| {
            let mut tokenized = false;
            manager.visit_branch_unmaterialized(&mut |entry: &serde_json::Value| {
                tokenized = tokenized
                    || entry["message"]["details"]["phases"][0]["tasks"][0]["content"]
                        .as_str()
                        .is_some_and(|text| text.starts_with(maho_core::RESIDENT_STRING_PREFIX));
            });
            tokenized
        });
        assert!(tokenized);
        let host = HostBranch(&session);
        let full = maho_ext_api::SessionManager::get_branch(&host);
        assert_eq!(full.len(), 12);
        for todo_state in [false, true] {
            let (tail, claim) = agent_end_branch(&host, todo_state, None);
            assert_matches_whole_branch(&tail, &full, todo_state, "host");
            assert_eq!(claim, None);
        }
        let (tail, _) = agent_end_branch(&host, true, None);
        // Back to the todo result, materialized with its full task text.
        assert_eq!(tail.len(), 11);
        assert_eq!(crate::todo_gate::open_todo_task_contents(&tail), [task]);
        session.dispose().await;
    }
    #[test]
    fn backstop_reasons_decided_before_the_todo_state_ignore_the_branch() {
        let capture = Arc::new(Capture::new());
        let transport = maho_ext_api::ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let full = branch_of(&agent_end_branch_pool(), &[2, 0, 1]);
        let empty: &[maho_ext_api::SessionEntry] = &[];
        let clean = maho_core::agent_abort_provenance::AgentEndEvent {
            messages: vec![maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::Assistant(Arc::new(
                    maho_ai::providers::faux::faux_assistant_message(
                        "Continuing parser work.",
                        Default::default(),
                    ),
                )),
            )],
            aborted: false,
            abort_source: None,
            will_retry: false,
        };
        let mut aborted = clean.clone();
        aborted.aborted = true;
        let mut ctx = crate::test_context::context();
        assert_eq!(
            crate::todo_owed_backstop::suppressed_before_todo_state(&ctx, &clean),
            None
        );
        for (mode, event, reason) in [
            (
                maho_ext_api::ExtensionMode::Print,
                &clean,
                "non-interactive",
            ),
            (maho_ext_api::ExtensionMode::Json, &clean, "non-interactive"),
            (maho_ext_api::ExtensionMode::Tui, &aborted, "not-clean"),
        ] {
            ctx.mode = mode;
            assert_eq!(
                crate::todo_owed_backstop::suppressed_before_todo_state(&ctx, event),
                Some(reason)
            );
            for branch in [full.as_slice(), empty] {
                let outcome = crate::todo_owed_backstop::TodoOwedBackstop::default()
                    .after_agent_end(&api, &ctx, (event, branch), None, (false, &[]), true)
                    .unwrap();
                assert_eq!(outcome, reason);
            }
        }
        assert!(capture.messages.lock().unwrap().is_empty());
    }
    #[tokio::test]
    async fn concurrent_admission_delivers_once_and_records_before_followup() {
        let dir = tempfile::tempdir().unwrap();
        let reference = crate::types::GoalStoreRef {
            base_dir: dir.path().into(),
            thread_id: "s".into(),
        };
        let stored = reference.clone();
        let resolver: crate::accounting_hooks::GoalStoreReference =
            Arc::new(move |_| stored.clone());
        let runtime = Arc::new(GoalRuntime::new(resolver.clone(), Arc::new(|| 0.0)));
        let capture = Arc::new(Capture::new());
        let transport = maho_ext_api::ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let owner = Arc::new(GoalDelivery::new(
            runtime.clone(),
            resolver,
            Arc::new(|| 0.0),
            &api,
        ));
        let mut ctx = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut ctx);
        ctx.has_ui = false;
        let goal = crate::store::create_goal(&reference, "work", None, 0)
            .await
            .unwrap();
        let (first, second) = tokio::join!(
            owner.queue(&ctx, &goal, GoalContinuationPath::SessionStart),
            owner.queue(&ctx, &goal, GoalContinuationPath::SessionStart)
        );
        first.unwrap();
        second.unwrap();
        assert_eq!(capture.messages.lock().unwrap().len(), 1);
        assert_eq!(
            crate::store::read_goal(&reference)
                .unwrap()
                .unwrap()
                .consecutive_continuations,
            Some(1)
        );
        assert!(!capture.messages.lock().unwrap()[0].display);
        runtime
            .event(
                &ExtensionEvent::SessionShutdown(maho_ext_api::SessionShutdownEvent {
                    closed: false,
                    reason: maho_ext_api::SessionReason::Quit,
                    target_session_file: None,
                    signal: None,
                }),
                &ctx,
            )
            .await
            .unwrap();
        session.dispose().await;
    }
    #[tokio::test]
    async fn agent_settled_delivers_staged_provider_recovery() {
        use maho_ext_api::*;
        let dir = tempfile::tempdir().unwrap();
        let reference = crate::types::GoalStoreRef {
            base_dir: dir.path().into(),
            thread_id: "s".into(),
        };
        let stored = reference.clone();
        let resolver: crate::accounting_hooks::GoalStoreReference =
            Arc::new(move |_| stored.clone());
        let runtime = Arc::new(GoalRuntime::new(resolver.clone(), Arc::new(|| 2000.0)));
        let goal = crate::store::create_goal(&reference, "work", None, 0)
            .await
            .unwrap();
        let capture = Arc::new(Capture::new());
        let transport = ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let owner = Arc::new(GoalDelivery::new(
            runtime.clone(),
            resolver,
            Arc::new(|| 2000.0),
            &api,
        ));
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        context.has_ui = false;
        let mut assistant =
            maho_ai::providers::faux::faux_assistant_message("", Default::default());
        assistant.stop_reason = maho_ai::types::StopReason::Error;
        assistant.error_message = Some("provider transport unavailable".into());
        let message = maho_agent::types::AgentMessage::Llm(maho_ai::types::Message::Assistant(
            std::sync::Arc::new(assistant),
        ));
        runtime
            .event(
                &ExtensionEvent::AgentEnd {
                    messages: vec![message],
                    aborted: Some(false),
                    abort_source: None,
                    will_retry: Some(false),
                },
                &context,
            )
            .await
            .unwrap();
        owner
            .event(
                &ExtensionEvent::AgentSettled {
                    fallback_exhausted: None,
                },
                &context,
                Some(&goal),
            )
            .await
            .unwrap();
        assert_eq!(capture.messages.lock().unwrap().len(), 1);
        assert_eq!(
            crate::store::read_goal(&reference)
                .unwrap()
                .unwrap()
                .consecutive_continuations,
            Some(1)
        );
        runtime
            .event(
                &ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                    closed: false,
                    reason: SessionReason::Quit,
                    target_session_file: None,
                    signal: None,
                }),
                &context,
            )
            .await
            .unwrap();
        session.dispose().await;
    }
    // senpi#3709/#4085: the ladder report on `agent_settled` arms the goal's wait on the reset it named, and a
    // limit that outlasts the re-checks parks the goal and is announced once, on the bus and to the person.
    #[tokio::test]
    async fn an_exhausted_ladder_on_settle_waits_for_the_reset_and_announces_the_park() {
        use maho_ext_api::*;
        let dir = tempfile::tempdir().unwrap();
        let reference = crate::types::GoalStoreRef {
            base_dir: dir.path().into(),
            thread_id: "s".into(),
        };
        let stored = reference.clone();
        let resolver: crate::accounting_hooks::GoalStoreReference =
            Arc::new(move |_| stored.clone());
        let runtime = Arc::new(GoalRuntime::new(resolver.clone(), Arc::new(|| 2000.0)));
        let goal = crate::store::create_goal(&reference, "work", None, 0)
            .await
            .unwrap();
        let capture = Arc::new(Capture::new());
        let transport = ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let announced = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = announced.clone();
        let _subscription = api.events.on(
            crate::monitor_continuation::GOAL_LIMIT_WAIT_PARKED_EVENT,
            Arc::new(move |data| seen.lock().unwrap().push(data.clone())),
        );
        let owner = Arc::new(GoalDelivery::new(
            runtime.clone(),
            resolver,
            Arc::new(|| 2000.0),
            &api,
        ));
        let ui = Arc::new(crate::test_context::Ui::default());
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        context.ui = ui.clone();
        runtime.monitor.lock().unwrap().sync_goal(Some(&goal));
        let settled = |resume_at| ExtensionEvent::AgentSettled {
            fallback_exhausted: Some(FallbackExhausted { resume_at }),
        };

        owner
            .event(&settled(Some(3_602_000)), &context, Some(&goal))
            .await
            .unwrap();
        let timer = runtime
            .monitor
            .lock()
            .unwrap()
            .armed_timer
            .expect("the reset is waited out");
        assert_eq!(
            timer.kind,
            crate::wait_progress::GoalWaitKind::ProviderRetry
        );
        assert_eq!(timer.due_at_ms, 3_603_000.0);
        for _ in 1..crate::provider_retry::GOAL_LIMIT_WAIT_WAKE_LIMIT {
            owner
                .event(&settled(None), &context, Some(&goal))
                .await
                .unwrap();
        }
        assert!(announced.lock().unwrap().is_empty());
        assert!(ui.notices.lock().unwrap().is_empty());
        owner
            .event(&settled(None), &context, Some(&goal))
            .await
            .unwrap();
        assert!(runtime.monitor.lock().unwrap().armed_timer.is_none());
        assert_eq!(
            *announced.lock().unwrap(),
            vec![serde_json::json!({
                "goalId": goal.id,
                "wakes": crate::provider_retry::GOAL_LIMIT_WAIT_WAKE_LIMIT,
            })]
        );
        assert_eq!(
            *ui.notice_types.lock().unwrap(),
            [NotificationType::Warning]
        );
        assert!(
            capture.messages.lock().unwrap().is_empty(),
            "a waiting or parked goal queues nothing"
        );
        let shutdown = ExtensionEvent::SessionShutdown(SessionShutdownEvent {
            closed: false,
            reason: SessionReason::Quit,
            target_session_file: None,
            signal: None,
        });
        owner.event(&shutdown, &context, None).await.unwrap();
        runtime.event(&shutdown, &context).await.unwrap();
        session.dispose().await;
    }
    // senpi#3900: a turn-end report deferred for a predicted retry is emitted once the host decides
    // the continuation, at AgentStart, with the decided continuation in it.
    #[tokio::test]
    async fn a_deferred_turn_end_report_is_emitted_on_the_decided_continuation() {
        use maho_ext_api::*;
        let dir = tempfile::tempdir().unwrap();
        let reference = crate::types::GoalStoreRef {
            base_dir: dir.path().into(),
            thread_id: "s".into(),
        };
        let stored = reference.clone();
        let resolver: crate::accounting_hooks::GoalStoreReference =
            Arc::new(move |_| stored.clone());
        let runtime = Arc::new(GoalRuntime::new(resolver.clone(), Arc::new(|| 2000.0)));
        let goal = crate::store::create_goal(&reference, "work", None, 0)
            .await
            .unwrap();
        let capture = Arc::new(Capture::new());
        let transport = ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let owner = Arc::new(GoalDelivery::new(
            runtime.clone(),
            resolver,
            Arc::new(|| 2000.0),
            &api,
        ));
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session_with_continuation(&mut context, "retry");
        context.has_ui = false;
        let assistant =
            maho_ai::providers::faux::faux_assistant_message("step", Default::default());
        let message = maho_agent::types::AgentMessage::Llm(maho_ai::types::Message::Assistant(
            std::sync::Arc::new(assistant),
        ));
        // A predicted retry defers the report: the host has not decided yet. The goal extension
        // drives the runtime and then the delivery for one event, so the test does too. No goal is
        // passed, so this end queues no continuation of its own.
        let end = ExtensionEvent::AgentEnd {
            messages: vec![message],
            aborted: Some(false),
            abort_source: None,
            will_retry: Some(true),
        };
        runtime.event(&end, &context).await.unwrap();
        owner.event(&end, &context, None).await.unwrap();
        assert!(
            owner.pending_report.lock().unwrap().is_some(),
            "a predicted retry defers the report"
        );
        assert!(capture.messages.lock().unwrap().is_empty());
        // The host decided a continuation: the next run's start reports the deferred end.
        owner
            .event(&ExtensionEvent::AgentStart, &context, Some(&goal))
            .await
            .unwrap();
        assert!(owner.pending_report.lock().unwrap().is_none());
        let facts = owner.last_facts.lock().unwrap().clone().expect("facts");
        assert!(facts.input.expect("input").will_retry);
        runtime
            .event(
                &ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                    closed: false,
                    reason: SessionReason::Quit,
                    target_session_file: None,
                    signal: None,
                }),
                &context,
            )
            .await
            .unwrap();
        session.dispose().await;
    }

    // senpi#3900: a deferred report consumed at AgentSettled carries the continuation the host decided,
    // and a required-compaction decision reads as its own continuation.
    #[tokio::test]
    async fn a_deferred_turn_end_report_reads_the_decided_continuation_on_settle() {
        use maho_ext_api::*;
        let assistant =
            maho_ai::providers::faux::faux_assistant_message("step", Default::default());
        let message = maho_agent::types::AgentMessage::Llm(maho_ai::types::Message::Assistant(
            std::sync::Arc::new(assistant),
        ));
        let end = ExtensionEvent::AgentEnd {
            messages: vec![message],
            aborted: Some(false),
            abort_source: None,
            will_retry: Some(true),
        };
        for continuation in ["settled", "required-compaction"] {
            let dir = tempfile::tempdir().unwrap();
            let reference = crate::types::GoalStoreRef {
                base_dir: dir.path().into(),
                thread_id: "s".into(),
            };
            let stored = reference.clone();
            let resolver: crate::accounting_hooks::GoalStoreReference =
                Arc::new(move |_| stored.clone());
            let runtime = Arc::new(GoalRuntime::new(resolver.clone(), Arc::new(|| 2000.0)));
            let capture = Arc::new(Capture::new());
            let transport = ExtensionRuntime::default();
            transport.bind(capture.clone());
            let api = ExtensionApi::new(
                LoadedExtension::new("goal", "/tmp".into(), Default::default()),
                Default::default(),
                Default::default(),
                transport,
            );
            let reports = Arc::new(Mutex::new(Vec::new()));
            let seen = reports.clone();
            let subscription = api.events.on(
                crate::turn_end_liveness::TURN_END_LIVENESS_EVENT,
                Arc::new(move |data| seen.lock().unwrap().push(data.clone())),
            );
            let owner = Arc::new(GoalDelivery::new(
                runtime.clone(),
                resolver,
                Arc::new(|| 2000.0),
                &api,
            ));
            let mut context = crate::test_context::context();
            let session =
                crate::test_context::bind_session_with_continuation(&mut context, continuation);
            context.has_ui = false;
            runtime.event(&end, &context).await.unwrap();
            owner.event(&end, &context, None).await.unwrap();
            assert!(
                owner.pending_report.lock().unwrap().is_some(),
                "a predicted retry defers the report"
            );
            assert!(reports.lock().unwrap().is_empty(), "nothing reported yet");
            // The host decided the continuation; the settled end reports it.
            owner
                .event(
                    &ExtensionEvent::AgentSettled {
                        fallback_exhausted: None,
                    },
                    &context,
                    None,
                )
                .await
                .unwrap();
            assert!(owner.pending_report.lock().unwrap().is_none());
            {
                let reports = reports.lock().unwrap();
                assert_eq!(reports.len(), 1, "{continuation}: {reports:?}");
                assert_eq!(
                    reports[0]["input"]["endedBy"], "clean",
                    "{continuation}: a decided end classifies as settled"
                );
                assert_eq!(reports[0]["input"]["willRetry"], false, "{continuation}");
                if continuation == "required-compaction" {
                    assert_eq!(reports[0]["verdict"]["kind"], "held", "{reports:?}");
                    assert_eq!(
                        reports[0]["verdict"]["reason"], "required-compaction",
                        "{reports:?}"
                    );
                }
            }
            drop(subscription);
            runtime
                .event(
                    &ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                        closed: false,
                        reason: SessionReason::Quit,
                        target_session_file: None,
                        signal: None,
                    }),
                    &context,
                )
                .await
                .unwrap();
            session.dispose().await;
        }
    }

    // senpi#3900: a clean end that leaves a person input queued while the host's continuation decision is
    // still open defers the report, and the decided continuation is read once it settles.
    #[tokio::test]
    async fn a_queued_person_input_with_an_open_decision_defers_the_turn_end_report() {
        use maho_ext_api::*;
        let assistant =
            maho_ai::providers::faux::faux_assistant_message("step", Default::default());
        let message = maho_agent::types::AgentMessage::Llm(maho_ai::types::Message::Assistant(
            std::sync::Arc::new(assistant),
        ));
        let end = ExtensionEvent::AgentEnd {
            messages: vec![message],
            aborted: Some(false),
            abort_source: None,
            will_retry: Some(false),
        };
        let dir = tempfile::tempdir().unwrap();
        let reference = crate::types::GoalStoreRef {
            base_dir: dir.path().into(),
            thread_id: "s".into(),
        };
        let stored = reference.clone();
        let resolver: crate::accounting_hooks::GoalStoreReference =
            Arc::new(move |_| stored.clone());
        let runtime = Arc::new(GoalRuntime::new(resolver.clone(), Arc::new(|| 2000.0)));
        let capture = Arc::new(Capture::new());
        let transport = ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let owner = Arc::new(GoalDelivery::new(
            runtime.clone(),
            resolver,
            Arc::new(|| 2000.0),
            &api,
        ));
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session_with_pending_input(&mut context);
        context.has_ui = false;
        runtime.event(&end, &context).await.unwrap();
        owner.event(&end, &context, None).await.unwrap();
        assert!(
            owner.pending_report.lock().unwrap().is_some(),
            "an open continuation decision defers the report"
        );
        assert!(capture.messages.lock().unwrap().is_empty());
        runtime
            .event(
                &ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                    closed: false,
                    reason: SessionReason::Quit,
                    target_session_file: None,
                    signal: None,
                }),
                &context,
            )
            .await
            .unwrap();
        session.dispose().await;
    }

    /// A monitor wait that came due while busy is delivered on settle with the timer path's admission: the
    /// reply that follows awaits the wake instead of counting as an idle no-progress reply.
    #[tokio::test]
    async fn a_monitor_wait_due_while_busy_marks_the_wake_reply_on_settle() {
        use maho_ext_api::*;
        let dir = tempfile::tempdir().unwrap();
        let reference = crate::types::GoalStoreRef {
            base_dir: dir.path().into(),
            thread_id: "s".into(),
        };
        let stored = reference.clone();
        let resolver: crate::accounting_hooks::GoalStoreReference =
            Arc::new(move |_| stored.clone());
        let runtime = Arc::new(GoalRuntime::new(resolver.clone(), Arc::new(|| 2000.0)));
        let goal = crate::store::create_goal(&reference, "work", None, 0)
            .await
            .unwrap();
        let capture = Arc::new(Capture::new());
        let transport = ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let owner = Arc::new(GoalDelivery::new(
            runtime.clone(),
            resolver,
            Arc::new(|| 2000.0),
            &api,
        ));
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        context.has_ui = false;
        {
            let mut monitor = runtime.monitor.lock().unwrap();
            monitor.sync_goal(Some(&goal));
            // Due at 1000 against a settle at 2000: the wait expired while the session was busy.
            monitor.arm_timer(
                crate::wait_progress::GoalWaitKind::Monitor,
                1000.0,
                1000.0,
                true,
                0.0,
            );
            assert!(!monitor.awaiting_monitor_wake_reply);
        }
        owner
            .event(
                &ExtensionEvent::AgentSettled {
                    fallback_exhausted: None,
                },
                &context,
                Some(&goal),
            )
            .await
            .unwrap();
        assert!(
            runtime.monitor.lock().unwrap().awaiting_monitor_wake_reply,
            "the settle path noted the monitor wake as admitted, like the timer path"
        );
        runtime
            .event(
                &ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                    closed: false,
                    reason: SessionReason::Quit,
                    target_session_file: None,
                    signal: None,
                }),
                &context,
            )
            .await
            .unwrap();
        session.dispose().await;
    }
    /// senpi d634b9b2fc (#5160, keeps #4050): a user turn ending with a live wake source arms the user grace,
    /// not a monitor wait; the grace re-parks on the source only when it fires.
    #[tokio::test]
    async fn a_user_turn_keeps_the_grace_despite_a_live_wake_source() {
        use maho_ext_api::*;
        let dir = tempfile::tempdir().unwrap();
        let reference = crate::types::GoalStoreRef {
            base_dir: dir.path().into(),
            thread_id: "s".into(),
        };
        let stored = reference.clone();
        let resolver: crate::accounting_hooks::GoalStoreReference =
            Arc::new(move |_| stored.clone());
        let runtime = Arc::new(GoalRuntime::new(resolver.clone(), Arc::new(|| 2000.0)));
        let goal = crate::store::create_goal(&reference, "work", None, 0)
            .await
            .unwrap();
        let capture = Arc::new(Capture::new());
        let transport = ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let owner = Arc::new(GoalDelivery::new(
            runtime.clone(),
            resolver,
            Arc::new(|| 2000.0),
            &api,
        ));
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        context.has_ui = false;
        {
            let mut monitor = runtime.monitor.lock().unwrap();
            monitor.sync_goal(Some(&goal));
            let _ =
                monitor.set_wake_source_count("terminal-monitors", 1.0, &[], 2000.0, 1_800_000.0);
            monitor.note_user_prompt();
        }
        owner
            .event(
                &ExtensionEvent::AgentEnd {
                    messages: vec![maho_agent::types::AgentMessage::Llm(
                        maho_ai::types::Message::Assistant(Arc::new(
                            maho_ai::providers::faux::faux_assistant_message(
                                "Armed a monitor for the build.",
                                Default::default(),
                            ),
                        )),
                    )],
                    aborted: Some(false),
                    abort_source: None,
                    will_retry: Some(false),
                },
                &context,
                Some(&goal),
            )
            .await
            .unwrap();
        {
            let monitor = runtime.monitor.lock().unwrap();
            assert_eq!(
                monitor.scheduled_continuation(),
                Some(crate::wait_progress::GoalWaitKind::UserGrace),
                "a person's turn keeps the grace even with a live wake source"
            );
            assert!(!monitor.ended_turn_was_user_initiated);
        }
        assert!(capture.messages.lock().unwrap().is_empty());
        // The grace fires with the source still live: it re-parks on the monitor instead of re-prompting.
        {
            let mut monitor = runtime.monitor.lock().unwrap();
            assert!(
                monitor
                    .take_due_continuation(12_000.0, true, false)
                    .is_none()
            );
            assert_eq!(
                monitor.scheduled_continuation(),
                Some(crate::wait_progress::GoalWaitKind::Monitor)
            );
        }
        assert!(capture.messages.lock().unwrap().is_empty());
        runtime
            .event(
                &ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                    closed: false,
                    reason: SessionReason::Quit,
                    target_session_file: None,
                    signal: None,
                }),
                &context,
            )
            .await
            .unwrap();
        session.dispose().await;
    }
    #[tokio::test]
    async fn session_start_queues_active_goal_and_suppresses_continuation_flood() {
        use maho_ext_api::*;
        let dir = tempfile::tempdir().unwrap();
        let reference = crate::types::GoalStoreRef {
            base_dir: dir.path().into(),
            thread_id: "s".into(),
        };
        let stored = reference.clone();
        let resolver: crate::accounting_hooks::GoalStoreReference =
            Arc::new(move |_| stored.clone());
        let runtime = Arc::new(GoalRuntime::new(resolver.clone(), Arc::new(|| 0.0)));
        // Production registration (extension.rs) sets the owner before SessionStart.
        runtime.set_owner();
        let goal = crate::store::create_goal(&reference, "work", None, 0)
            .await
            .unwrap();
        let capture = Arc::new(Capture::new());
        let transport = ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let owner = Arc::new(GoalDelivery::new(
            runtime.clone(),
            resolver,
            Arc::new(|| 0.0),
            &api,
        ));
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        context.has_ui = false;
        runtime
            .event(
                &ExtensionEvent::SessionStart(SessionStartEvent {
                    sizes_only: false,
                    reason: SessionReason::Startup,
                    initial_model_provenance: None,
                    previous_session_file: None,
                    attended: None,
                }),
                &context,
            )
            .await
            .unwrap();
        owner
            .event(
                &ExtensionEvent::SessionStart(SessionStartEvent {
                    sizes_only: false,
                    reason: SessionReason::Startup,
                    initial_model_provenance: None,
                    previous_session_file: None,
                    attended: None,
                }),
                &context,
                Some(&goal),
            )
            .await
            .unwrap();
        assert_eq!(capture.messages.lock().unwrap().len(), 1);
        let flood = vec![
            SessionEntry {
                id: "c".into(),
                parent_id: None,
                timestamp: String::new(),
                kind: "custom_message".into(),
                data: serde_json::json!({"customType":"goal-continuation"})
            };
            usize::try_from(crate::continuation::GOAL_CONTINUATION_CAP).unwrap()
        ];
        struct Flood(Vec<SessionEntry>);
        impl ToolSessionManager for Flood {
            fn session_id(&self) -> &str {
                "s"
            }
            fn session_file(&self) -> Option<&std::path::Path> {
                None
            }
        }
        impl SessionManager for Flood {
            fn get_entries(&self) -> Vec<SessionEntry> {
                self.0.clone()
            }
            fn get_branch(&self) -> Vec<SessionEntry> {
                self.0.clone()
            }
            fn get_leaf_id(&self) -> Option<String> {
                None
            }
            fn get_session_name(&self) -> Option<String> {
                None
            }
        }
        context.session_manager = Arc::new(Flood(flood));
        owner
            .event(
                &ExtensionEvent::SessionStart(SessionStartEvent {
                    sizes_only: false,
                    reason: SessionReason::Startup,
                    initial_model_provenance: None,
                    previous_session_file: None,
                    attended: None,
                }),
                &context,
                Some(&goal),
            )
            .await
            .unwrap();
        assert_eq!(capture.messages.lock().unwrap().len(), 1);
        runtime
            .event(
                &ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                    closed: false,
                    reason: SessionReason::Quit,
                    target_session_file: None,
                    signal: None,
                }),
                &context,
            )
            .await
            .unwrap();
        session.dispose().await;
    }
    /// senpi#4085 (4085-goal-limit-wait-survives-restart.test.ts): a goal waiting out a provider
    /// limit resumes when its session reopens, and the re-check wake spends no continuation budget.
    mod limit_wait_reopen {
        use super::*;
        use maho_ai::types::{
            ProviderDiagnostic, ProviderDiagnosticCategory, ProviderDiagnosticEvidence, StopReason,
        };
        use maho_ext_api::{
            ExtensionContextActions, ExtensionRuntime, LoadedExtension, SessionEntry,
            SessionManager, SessionReason, SessionShutdownEvent, SessionStartEvent,
            ToolSessionManager,
        };
        use std::collections::BTreeMap;

        struct Branch {
            entries: Mutex<Vec<SessionEntry>>,
            actions: Arc<dyn ExtensionContextActions>,
            held_wakes: Arc<Mutex<Vec<String>>>,
        }
        impl ToolSessionManager for Branch {
            fn session_id(&self) -> &str {
                "s"
            }
            fn session_file(&self) -> Option<&std::path::Path> {
                None
            }
        }
        impl SessionManager for Branch {
            fn get_entries(&self) -> Vec<SessionEntry> {
                self.entries.lock().unwrap().clone()
            }
            fn get_branch(&self) -> Vec<SessionEntry> {
                self.entries.lock().unwrap().clone()
            }
            fn get_leaf_id(&self) -> Option<String> {
                None
            }
            fn get_session_name(&self) -> Option<String> {
                None
            }
            fn extension_context_actions(&self) -> Option<&dyn ExtensionContextActions> {
                Some(self.actions.as_ref())
            }
        }
        struct HeldActions {
            held: Arc<std::sync::atomic::AtomicBool>,
            held_wakes: Arc<Mutex<Vec<String>>>,
        }
        impl ExtensionContextActions for HeldActions {
            fn get_model(&self) -> Option<maho_ext_api::Model> {
                None
            }
            fn get_service_tier(&self) -> Option<maho_ext_api::ServiceTier> {
                None
            }
            fn get_scoped_models(&self) -> Vec<maho_ext_api::ScopedModel> {
                Vec::new()
            }
            fn get_agent_dir(&self) -> std::path::PathBuf {
                "/fixture/agent".into()
            }
            fn is_idle(&self) -> bool {
                true
            }
            fn engine_turns_held(&self) -> bool {
                self.held.load(std::sync::atomic::Ordering::SeqCst)
            }
            fn note_held_wake(&self, source: &str) {
                self.held_wakes.lock().unwrap().push(source.to_owned());
            }
            fn is_project_trusted(&self) -> bool {
                true
            }
            fn get_signal(&self) -> Option<maho_ext_api::AbortSignal> {
                None
            }
            fn get_thinking_level(&self) -> Option<maho_ext_api::ThinkingLevel> {
                None
            }
            fn abort(&self, _source: Option<maho_ext_api::AbortSource>) {}
            fn has_pending_messages(&self) -> bool {
                false
            }
            fn request_reload(&self) -> maho_ext_api::ExtensionFuture<'_, ()> {
                Box::pin(async { Err("unexpected reload".into()) })
            }
            fn is_compacting(&self) -> bool {
                false
            }
            fn check_reload_veto(
                &self,
            ) -> maho_ext_api::ExtensionFuture<'_, maho_ext_api::ReloadVetoDecision> {
                Box::pin(async { Ok(Default::default()) })
            }
            fn shutdown(&self) {}
            fn get_context_usage(&self) -> Option<maho_ext_api::ContextUsage> {
                None
            }
            fn get_compaction_settings(&self) -> maho_ext_api::CompactionSettings {
                panic!("unexpected compaction settings")
            }
            fn get_prompt_cache_safe_wait_seconds(&self) -> Option<f64> {
                None
            }
            fn get_prompt_cache_goal_backstop_max_seconds(&self) -> Option<f64> {
                None
            }
            fn get_prompt_cache_keep_alive_settings(
                &self,
            ) -> maho_ext_api::PromptCacheKeepAliveSettings {
                maho_ext_api::PromptCacheKeepAliveSettings {
                    enabled: false,
                    max_requests_per_session: 0,
                    max_cost_usd_per_session: 0.0,
                    margin_seconds: 0.0,
                }
            }
            fn get_look_at_settings(&self) -> maho_ext_api::LookAtSettings {
                panic!("unexpected settings")
            }
            fn get_ask_user_settings(&self) -> maho_ext_api::AskUserSettings {
                panic!("unexpected settings")
            }
            fn get_image_settings(&self) -> maho_ext_api::ImageSettings {
                panic!("unexpected settings")
            }
            fn session_settings(&self) -> &dyn maho_ext_api::ExtensionSessionSettings {
                panic!("unexpected settings")
            }
            fn compact(&self, _options: maho_ext_api::CompactOptions) {
                panic!("unexpected compaction")
            }
            fn prepare_provider_request(
                &self,
                _messages: Vec<maho_agent::types::AgentMessage>,
            ) -> maho_ext_api::ExtensionFuture<'_, maho_ext_api::ProviderRequestPreparation>
            {
                Box::pin(async { Err("unexpected provider request".into()) })
            }
            fn begin_compaction(
                &self,
                _options: maho_ext_api::BeginCompactionOptions,
            ) -> Option<maho_ext_api::AbortSignal> {
                panic!("unexpected compaction")
            }
            fn update_compaction(&self, _options: maho_ext_api::UpdateCompactionOptions) {
                panic!("unexpected compaction")
            }
            fn end_compaction(&self, _options: maho_ext_api::EndCompactionOptions) {
                panic!("unexpected compaction")
            }
            fn get_message_revision(&self) -> u64 {
                0
            }
            fn apply_compaction(
                &self,
                _result: maho_ext_api::CompactionResult,
                _options: maho_ext_api::ApplyCompactionOptions,
            ) -> maho_ext_api::ExtensionFuture<'_, maho_ext_api::ApplyCompactionResult>
            {
                Box::pin(async { Err("unexpected compaction".into()) })
            }
            fn get_system_prompt(&self) -> String {
                String::new()
            }
            fn get_system_prompt_options(&self) -> maho_ext_api::BuildSystemPromptOptions {
                Default::default()
            }
            fn get_loaded_hook_sources(&self) -> maho_ext_api::LoadedHookSources {
                panic!("unexpected hooks")
            }
            fn kernel_tools(&self) -> Option<&dyn maho_ext_api::ExtensionKernelTools> {
                None
            }
        }
        #[derive(Clone, Copy)]
        enum Answer {
            RateLimit,
            StatusOnly429,
            Outage,
            Served,
        }
        fn answer_entry(answer: Answer) -> SessionEntry {
            let mut message =
                maho_ai::providers::faux::faux_assistant_message("", Default::default());
            // The harness clock starts at the paused runtime's epoch (see `Reopen::start`); the faux
            // message otherwise stamps a real wall-clock instant that is ~55 years ahead of the frozen
            // fixture clock, which would re-arm a restart wait no paused advance can reach.
            message.timestamp = 0;
            match answer {
                Answer::Served => {
                    message.stop_reason = StopReason::Stop;
                }
                Answer::RateLimit | Answer::StatusOnly429 | Answer::Outage => {
                    message.stop_reason = StopReason::Error;
                    message.error_message = Some("refused".into());
                    let (category, http_status) = match answer {
                        Answer::RateLimit => (ProviderDiagnosticCategory::RateLimit, Some(429)),
                        Answer::StatusOnly429 => (ProviderDiagnosticCategory::Unknown, Some(429)),
                        Answer::Outage => {
                            (ProviderDiagnosticCategory::ProviderUnavailable, Some(503))
                        }
                        Answer::Served => unreachable!(),
                    };
                    message.provider_diagnostic = Some(ProviderDiagnostic {
                        category,
                        http_status,
                        code: None,
                        evidence: ProviderDiagnosticEvidence::StructuredCode,
                        resets_at: None,
                        account_pool: None,
                    });
                }
            }
            SessionEntry {
                id: "a".into(),
                parent_id: None,
                timestamp: String::new(),
                kind: "message".into(),
                data: serde_json::json!({"message": serde_json::to_value(&message).unwrap()}),
            }
        }
        fn wake(answers: &[Answer]) -> Vec<SessionEntry> {
            let mut entries = vec![SessionEntry {
                id: "c".into(),
                parent_id: None,
                timestamp: String::new(),
                kind: "custom_message".into(),
                data: serde_json::json!({"customType":"goal-continuation"}),
            }];
            entries.extend(answers.iter().map(|answer| answer_entry(*answer)));
            entries
        }
        fn wakes(count: usize, answers: &[Answer]) -> Vec<SessionEntry> {
            (0..count).flat_map(|_| wake(answers)).collect()
        }
        fn user_entry() -> SessionEntry {
            SessionEntry {
                id: "u".into(),
                parent_id: None,
                timestamp: String::new(),
                kind: "message".into(),
                data: serde_json::json!({"message":{"role":"user"}}),
            }
        }
        struct Reopen {
            reference: crate::types::GoalStoreRef,
            runtime: Arc<GoalRuntime>,
            owner: Arc<GoalDelivery>,
            capture: Arc<Capture>,
            branch: Arc<Branch>,
            context: ExtensionContext,
            session: maho_core::agent_session::AgentSession,
            ui: Arc<crate::test_context::Ui>,
            held: Arc<std::sync::atomic::AtomicBool>,
            _dir: tempfile::TempDir,
        }
        impl Reopen {
            async fn start(
                trailing: Vec<SessionEntry>,
                held: bool,
                counters: Option<(Option<u64>, Option<u64>)>,
            ) -> Self {
                let dir = tempfile::tempdir().unwrap();
                let reference = crate::types::GoalStoreRef {
                    base_dir: dir.path().into(),
                    thread_id: "s".into(),
                };
                let stored = reference.clone();
                let resolver: crate::accounting_hooks::GoalStoreReference =
                    Arc::new(move |_| stored.clone());
                // One clock for the runtime, the delivery owner and the fixture messages: it tracks the
                // (possibly paused) tokio clock, so `tokio::time::advance` moves both the armed timer and
                // the `now()` the due-check compares against. Production uses wall-clock epoch ms; the
                // absolute offset is irrelevant because the restart delay only measures differences.
                let clock_base = tokio::time::Instant::now();
                let now: Arc<dyn Fn() -> f64 + Send + Sync> =
                    Arc::new(move || clock_base.elapsed().as_secs_f64() * 1000.0);
                let runtime = Arc::new(GoalRuntime::new(resolver.clone(), now.clone()));
                runtime.set_owner();
                let capture = Arc::new(Capture::new());
                let transport = ExtensionRuntime::default();
                transport.bind(capture.clone());
                let api = ExtensionApi::new(
                    LoadedExtension::new("goal", "/tmp".into(), Default::default()),
                    Default::default(),
                    Default::default(),
                    transport,
                );
                let owner = Arc::new(GoalDelivery::new(
                    runtime.clone(),
                    resolver,
                    now.clone(),
                    &api,
                ));
                let mut context = crate::test_context::context();
                let session = crate::test_context::bind_session(&mut context);
                let ui = Arc::new(crate::test_context::Ui::default());
                context.ui = ui.clone();
                let held_flag = Arc::new(std::sync::atomic::AtomicBool::new(held));
                let held_wakes = Arc::new(Mutex::new(Vec::new()));
                let actions: Arc<dyn ExtensionContextActions> = Arc::new(HeldActions {
                    held: held_flag.clone(),
                    held_wakes: held_wakes.clone(),
                });
                let mut entries = vec![user_entry()];
                entries.extend(trailing);
                let branch = Arc::new(Branch {
                    entries: Mutex::new(entries),
                    actions,
                    held_wakes,
                });
                context.session_manager = branch.clone();
                crate::store::create_goal(&reference, "Keep working", None, 0)
                    .await
                    .unwrap();
                if let Some((consecutive, no_progress)) = counters {
                    let mut stored_goal = crate::store::read_goal(&reference).unwrap().unwrap();
                    stored_goal.consecutive_continuations = consecutive;
                    stored_goal.no_progress_continuations = no_progress;
                    crate::store::write_goal(&reference, Some(&stored_goal))
                        .await
                        .unwrap();
                }
                Self {
                    reference,
                    runtime,
                    owner,
                    capture,
                    branch,
                    context,
                    session,
                    ui,
                    held: held_flag,
                    _dir: dir,
                }
            }
            async fn reopen(&self, reason: SessionReason) {
                let event = ExtensionEvent::SessionStart(SessionStartEvent {
                    sizes_only: false,
                    reason,
                    initial_model_provenance: None,
                    previous_session_file: None,
                    attended: None,
                });
                let goal = self.runtime.event(&event, &self.context).await.unwrap();
                self.owner
                    .event(&event, &self.context, goal.as_ref())
                    .await
                    .unwrap();
            }
            async fn release(&self) {
                self.held.store(false, std::sync::atomic::Ordering::SeqCst);
                let event = ExtensionEvent::HeldWakesReleased {
                    sources: BTreeMap::from([("goal".to_owned(), 1)]),
                };
                let goal = self.runtime.event(&event, &self.context).await.unwrap();
                self.owner
                    .event(&event, &self.context, goal.as_ref())
                    .await
                    .unwrap();
            }
            fn sent(&self) -> Vec<String> {
                self.capture
                    .messages
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|message| message.custom_type.clone())
                    .collect()
            }
            fn goal(&self) -> Goal {
                crate::store::read_goal(&self.reference).unwrap().unwrap()
            }
            fn notices(&self) -> Vec<String> {
                self.ui.notices.lock().unwrap().clone()
            }
            /// senpi#7449/#4085: a startup or resume re-arms the refused wake's retry instead of
            /// asking again during start, so the re-check lands only after the restart floor. Advance
            /// the paused clock to the armed wait's actual due time (the backoff depends on the attempt
            /// count, so a fixed 16s would not cover the capped ladder), then await the queued
            /// continuation's signal. The signal is awaited, not polled: a `yield_now` spin keeps the
            /// paused runtime non-idle, so its clock can never auto-advance and the deadline assert
            /// could never trip.
            async fn wake_after_restart(&self) {
                let due_at_ms = {
                    let monitor = self.runtime.monitor.lock().unwrap();
                    monitor
                        .armed_timer
                        .as_ref()
                        .expect("a restart that waits a provider error out arms one wait")
                        .due_at_ms
                };
                let now_ms = (self.owner.now)();
                let advance_ms = (due_at_ms - now_ms).max(0.0) as u64 + 1;
                // Register the wake before advancing so the send cannot be missed.
                let notified = self.capture.sent.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                tokio::time::advance(std::time::Duration::from_millis(advance_ms)).await;
                if self.sent().is_empty() {
                    tokio::time::timeout(std::time::Duration::from_secs(5), notified)
                        .await
                        .expect("the restart re-armed wake never queued a continuation");
                }
            }
            async fn finish(self) {
                self.runtime
                    .event(
                        &ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                            closed: false,
                            reason: SessionReason::Quit,
                            target_session_file: None,
                            signal: None,
                        }),
                        &self.context,
                    )
                    .await
                    .unwrap();
                self.session.dispose().await;
            }
        }
        const REFUSED_WAKES: usize = crate::continuation::GOAL_CONTINUATION_CAP as usize + 4;

        #[tokio::test(start_paused = true)]
        async fn reopen_rechecks_the_limit_after_more_refused_wakes_than_the_cap() {
            for reason in [SessionReason::Startup, SessionReason::Resume] {
                let harness =
                    Reopen::start(wakes(REFUSED_WAKES, &[Answer::RateLimit]), false, None).await;
                harness.reopen(reason).await;
                // senpi#7449: no send during start; the re-armed wake re-checks after the restart floor.
                assert!(
                    harness.sent().is_empty(),
                    "{reason:?} sends nothing during start"
                );
                harness.wake_after_restart().await;
                assert_eq!(
                    harness.sent(),
                    vec!["goal-continuation".to_owned()],
                    "{reason:?} re-checks the limit"
                );
                assert!(
                    harness.notices().is_empty(),
                    "{reason:?} raises no flood notice"
                );
                let goal = harness.goal();
                assert_eq!(goal.status, GoalStatus::Active);
                assert_eq!(goal.consecutive_continuations.unwrap_or(0), 0);
                harness.finish().await;
            }
            // Reload and Fork keep their immediate re-engage path (senpi#3853 / senpi#7449):
            // neither re-arms a restart delay.
            for reason in [SessionReason::Reload, SessionReason::Fork] {
                let harness =
                    Reopen::start(wakes(REFUSED_WAKES, &[Answer::RateLimit]), false, None).await;
                harness.reopen(reason).await;
                assert_eq!(
                    harness.sent(),
                    vec!["goal-continuation".to_owned()],
                    "{reason:?} re-engages at once"
                );
                harness.finish().await;
            }
        }

        /// senpi d43c3359ac (#5160): reload must leave a goal with a persisted continuation stop parked.
        #[tokio::test(start_paused = true)]
        async fn reload_keeps_a_stopped_goal_parked() {
            let harness = Reopen::start(Vec::new(), false, None).await;
            let mut stored = harness.goal();
            stored.continuation_stopped_at = Some(123);
            stored.continuation_stopped_detail =
                Some(crate::types::GoalContinuationStoppedDetail {
                    reason: "awaiting-input".into(),
                    consecutive_continuations: 2,
                    unattended_continuations: 0,
                    no_progress_continuations: 0,
                });
            crate::store::write_goal(&harness.reference, Some(&stored))
                .await
                .unwrap();
            harness.reopen(SessionReason::Reload).await;
            assert!(
                harness.sent().is_empty(),
                "reload must not re-engage a stopped goal"
            );
            assert_eq!(harness.goal(), stored);
            harness.finish().await;
        }

        #[tokio::test(start_paused = true)]
        async fn reopen_admits_a_refused_wake_despite_stored_counters() {
            for counters in [(Some(8), None), (None, Some(60))] {
                let harness =
                    Reopen::start(wakes(2, &[Answer::RateLimit]), false, Some(counters)).await;
                harness.reopen(SessionReason::Resume).await;
                assert!(harness.sent().is_empty(), "no send during start");
                harness.wake_after_restart().await;
                assert_eq!(harness.sent(), vec!["goal-continuation".to_owned()]);
                assert_eq!(harness.goal().status, GoalStatus::Active);
                harness.finish().await;
            }
        }

        #[tokio::test]
        async fn reopen_counts_an_outage_that_ended_a_mixed_ladder() {
            let harness = Reopen::start(
                wakes(REFUSED_WAKES, &[Answer::RateLimit, Answer::Outage]),
                false,
                None,
            )
            .await;
            harness.reopen(SessionReason::Startup).await;
            assert!(harness.sent().is_empty());
            assert_eq!(harness.notices().len(), 1);
            harness.finish().await;
        }

        /// senpi#7449: a goal whose newest run ended on a non-limit provider error (a 503 outage) is
        /// re-armed on restart just like a refused limit wake, as long as it is below the flood cap:
        /// the general session-start path calls the restart resume for any trailing provider failure,
        /// not only for limit waits. It sends nothing during start and re-checks after the restart floor.
        #[tokio::test(start_paused = true)]
        async fn reopen_rearms_a_non_limit_provider_error_after_restart() {
            for reason in [SessionReason::Startup, SessionReason::Resume] {
                let harness = Reopen::start(wakes(1, &[Answer::Outage]), false, None).await;
                harness.reopen(reason).await;
                assert!(
                    harness.sent().is_empty(),
                    "{reason:?} sends nothing during start for an outage either"
                );
                let kind = harness
                    .runtime
                    .monitor
                    .lock()
                    .unwrap()
                    .armed_timer
                    .as_ref()
                    .map(|timer| timer.kind);
                assert_eq!(
                    kind,
                    Some(crate::wait_progress::GoalWaitKind::ProviderRetry),
                    "{reason:?} re-arms the outage's retry wait"
                );
                harness.wake_after_restart().await;
                assert_eq!(
                    harness.sent(),
                    vec!["goal-continuation".to_owned()],
                    "{reason:?} re-checks after the restart floor"
                );
                harness.finish().await;
            }
        }

        #[tokio::test]
        async fn reopen_holds_the_recheck_while_engine_turns_are_held() {
            let harness =
                Reopen::start(wakes(REFUSED_WAKES, &[Answer::RateLimit]), true, None).await;
            harness.reopen(SessionReason::Resume).await;
            assert!(harness.sent().is_empty());
            assert_eq!(
                harness.branch.held_wakes.lock().unwrap().clone(),
                vec!["goal".to_owned()]
            );
            // The held guard returns before re-arming: a held engine records the wake but arms no
            // provider-retry timer (senpi#7449 guard `engineTurnsHeld() !== true`).
            assert!(
                harness
                    .runtime
                    .monitor
                    .lock()
                    .unwrap()
                    .armed_timer
                    .is_none(),
                "held turns do not re-arm a retry wait"
            );
            harness.finish().await;
        }

        #[tokio::test]
        async fn held_limit_recheck_releases_without_counting_a_new_continuation() {
            let harness =
                Reopen::start(wakes(2, &[Answer::RateLimit]), true, Some((Some(8), None))).await;
            harness.reopen(SessionReason::Resume).await;
            assert!(harness.sent().is_empty());
            assert_eq!(
                harness.branch.held_wakes.lock().unwrap().clone(),
                vec!["goal".to_owned()]
            );
            assert_eq!(harness.goal().consecutive_continuations, Some(8));
            harness.release().await;
            assert_eq!(harness.sent(), vec!["goal-continuation".to_owned()]);
            let goal = harness.goal();
            assert_eq!(goal.status, GoalStatus::Active);
            assert_eq!(goal.consecutive_continuations, Some(8));
            harness.finish().await;
        }

        // senpi#4085 (83b8fc2bb9): a goal whose cap and stall budget are both spent still gets the
        // limit re-check when the hold that recorded its wake is released, and spends neither budget.
        #[tokio::test]
        async fn a_hold_released_in_a_limit_wait_queues_its_wake_without_spending_budget() {
            let cap = crate::continuation::GOAL_CONTINUATION_CAP;
            let stall = crate::continuation::GOAL_NO_PROGRESS_CONTINUATION_LIMIT;
            let harness = Reopen::start(
                wakes(2, &[Answer::RateLimit]),
                true,
                Some((Some(cap), Some(stall))),
            )
            .await;
            harness.reopen(SessionReason::Resume).await;
            assert!(harness.sent().is_empty());
            assert_eq!(
                harness.branch.held_wakes.lock().unwrap().clone(),
                vec!["goal".to_owned()]
            );
            harness.release().await;
            assert_eq!(harness.sent(), vec!["goal-continuation".to_owned()]);
            let goal = harness.goal();
            assert_eq!(goal.status, GoalStatus::Active);
            assert_eq!(goal.consecutive_continuations, Some(cap));
            assert_eq!(goal.no_progress_continuations, Some(stall));
            harness.finish().await;
        }

        // The wake that follows the release of a Stop is queued the same way: the goal it resumes was
        // waiting out a limit when the Stop paused it.
        #[tokio::test]
        async fn a_stop_released_in_a_limit_wait_queues_its_wake_without_spending_budget() {
            let cap = crate::continuation::GOAL_CONTINUATION_CAP;
            let stall = crate::continuation::GOAL_NO_PROGRESS_CONTINUATION_LIMIT;
            let harness = Reopen::start(
                wakes(2, &[Answer::RateLimit]),
                false,
                Some((Some(cap), Some(stall))),
            )
            .await;
            let goal = harness.goal();
            harness.branch.entries.lock().unwrap().push(SessionEntry {
                id: "p".into(),
                parent_id: None,
                timestamp: String::new(),
                kind: "custom".into(),
                data: serde_json::json!({
                    "customType": crate::stop_pause::GOAL_STOP_PAUSED_ENTRY,
                    "data": {"goalId": goal.id},
                }),
            });
            let released = ExtensionEvent::HeldWakesReleased {
                sources: BTreeMap::new(),
            };
            harness
                .owner
                .event(&released, &harness.context, Some(&goal))
                .await
                .unwrap();
            assert_eq!(harness.sent(), vec!["goal-continuation".to_owned()]);
            let recorded = harness.goal();
            assert_eq!(recorded.status, GoalStatus::Active);
            assert_eq!(recorded.consecutive_continuations, Some(cap));
            assert_eq!(recorded.no_progress_continuations, Some(stall));
            harness.finish().await;
        }

        #[tokio::test]
        async fn fork_inherits_a_trailing_limit_wait_without_counting_it() {
            let harness = Reopen::start(wakes(2, &[Answer::RateLimit]), false, None).await;
            harness.reopen(SessionReason::Fork).await;
            assert_eq!(harness.sent(), vec!["goal-continuation".to_owned()]);
            assert_eq!(harness.goal().consecutive_continuations.unwrap_or(0), 0);
            harness.finish().await;
        }

        #[tokio::test(start_paused = true)]
        async fn reopen_does_not_count_wakes_refused_by_status_only_429_or_limit_ended_ladder() {
            for answers in [
                vec![Answer::StatusOnly429],
                vec![Answer::Outage, Answer::RateLimit],
            ] {
                let harness = Reopen::start(wakes(REFUSED_WAKES, &answers), false, None).await;
                harness.reopen(SessionReason::Startup).await;
                assert!(harness.sent().is_empty(), "no send during start");
                harness.wake_after_restart().await;
                assert_eq!(harness.sent(), vec!["goal-continuation".to_owned()]);
                assert!(harness.notices().is_empty());
                harness.finish().await;
            }
        }

        #[tokio::test]
        async fn reopen_still_holds_back_outage_and_served_floods() {
            let harness = Reopen::start(wakes(REFUSED_WAKES, &[Answer::Outage]), false, None).await;
            harness.reopen(SessionReason::Startup).await;
            assert!(harness.sent().is_empty());
            assert_eq!(harness.notices().len(), 1);
            harness.finish().await;

            let cap = crate::continuation::GOAL_CONTINUATION_CAP as usize;
            let mut entries = wakes(cap, &[Answer::Served]);
            entries.extend(wakes(REFUSED_WAKES, &[Answer::RateLimit]));
            let harness = Reopen::start(entries, false, None).await;
            harness.reopen(SessionReason::Startup).await;
            assert!(harness.sent().is_empty());
            assert_eq!(harness.notices().len(), 1);
            harness.finish().await;
        }

        #[tokio::test]
        async fn reopen_counts_the_wake_again_once_the_newest_one_ran() {
            let mut entries = wakes(3, &[Answer::RateLimit]);
            entries.extend(wake(&[Answer::Served]));
            let harness = Reopen::start(entries, false, None).await;
            harness.reopen(SessionReason::Startup).await;
            assert_eq!(harness.sent(), vec!["goal-continuation".to_owned()]);
            assert_eq!(harness.goal().consecutive_continuations, Some(1));
            harness.finish().await;
        }
    }
    mod no_progress_guard {
        //! Port of test/suite/regressions/omo-10280-goal-no-progress-guard.test.ts (senpi 903b8336),
        //! driven through the real agent_start/agent_end handlers of the runtime and delivery owner.
        use super::*;
        use maho_agent::types::{AgentMessage, CustomAgentMessage};
        use maho_ai::types::{Message, StopReason};
        use maho_ext_api::{
            ExtensionContextActions, ExtensionRuntime, LoadedExtension, SessionEntry,
            SessionManager, SessionReason, SessionShutdownEvent, ToolSessionManager,
        };
        struct Branch {
            entries: Mutex<Vec<SessionEntry>>,
            actions: Arc<dyn ExtensionContextActions>,
        }
        impl ToolSessionManager for Branch {
            fn session_id(&self) -> &str {
                "no-progress"
            }
            fn session_file(&self) -> Option<&std::path::Path> {
                None
            }
        }
        impl SessionManager for Branch {
            fn get_entries(&self) -> Vec<SessionEntry> {
                self.entries.lock().unwrap().clone()
            }
            fn get_branch(&self) -> Vec<SessionEntry> {
                self.get_entries()
            }
            fn get_leaf_id(&self) -> Option<String> {
                None
            }
            fn get_session_name(&self) -> Option<String> {
                None
            }
            fn extension_context_actions(&self) -> Option<&dyn ExtensionContextActions> {
                Some(self.actions.as_ref())
            }
        }
        fn assistant(text: &str) -> maho_ai::types::AssistantMessage {
            maho_ai::providers::faux::faux_assistant_message(text, Default::default())
        }
        fn narration(text: &str) -> Vec<AgentMessage> {
            vec![AgentMessage::Llm(Message::Assistant(std::sync::Arc::new(
                assistant(text),
            )))]
        }
        fn tool_turn(
            turn: usize,
            name: &str,
            arguments: serde_json::Value,
            text: &str,
            is_error: bool,
        ) -> Vec<AgentMessage> {
            let serde_json::Value::Object(arguments) = arguments else {
                panic!("arguments must be an object")
            };
            let call = maho_ai::providers::faux::faux_assistant_message(
                vec![maho_ai::providers::faux::faux_tool_call(
                    name,
                    arguments,
                    Some("call"),
                )],
                maho_ai::providers::faux::FauxAssistantMessageOptions {
                    stop_reason: Some(StopReason::ToolUse),
                    ..Default::default()
                },
            );
            let result = serde_json::from_value(serde_json::json!({
                "role": "toolResult", "toolCallId": "call", "toolName": name,
                "content": [{"type": "text", "text": text}], "isError": is_error, "timestamp": 0
            }))
            .unwrap();
            let mut messages = vec![
                AgentMessage::Llm(Message::Assistant(std::sync::Arc::new(call))),
                AgentMessage::Llm(Message::ToolResult(result)),
            ];
            messages.extend(narration(&format!(
                "step {turn} ({name}): looked at the result again"
            )));
            messages
        }
        fn edit_turn(turn: usize) -> Vec<AgentMessage> {
            tool_turn(
                turn,
                "edit",
                serde_json::json!({"path": format!("src/step-{turn}.ts"), "newText": format!("export const step = {turn};")}),
                &format!("Edited src/step-{turn}.ts"),
                false,
            )
        }
        fn test_run_output(turn: usize) -> String {
            format!(
                "(fail) parser > rejects empty input [0.41ms]\n 0 pass\n 1 fail\nRan 1 test across 1 file. [{:.2}ms]\nstarted 2026-10-17T18:{:02}:07Z pid {} run {:x}",
                40.0 + turn as f64 * 0.37,
                turn % 60,
                4100 + turn,
                0x9f3a_2b10_usize + turn
            )
        }
        fn same_failing_test_turn(turn: usize) -> Vec<AgentMessage> {
            tool_turn(
                turn,
                "bash",
                serde_json::json!({"command": "bun test src/parser.test.ts"}),
                &test_run_output(turn),
                true,
            )
        }
        fn swallowed_exit_with_counter_arg_turn(turn: usize) -> Vec<AgentMessage> {
            tool_turn(
                turn,
                "bash",
                serde_json::json!({"command": format!("bun test src/parser.test.ts --bail={turn}; true")}),
                &test_run_output(turn),
                false,
            )
        }
        fn advancing_poll_turn(turn: usize) -> Vec<AgentMessage> {
            tool_turn(
                turn,
                "bash_output",
                serde_json::json!({"bash_id": "bash_3"}),
                &format!("building {turn}/200 modules [{:.1}s]", turn as f64 * 1.7),
                false,
            )
        }
        fn monitor_notification(human_input: bool) -> AgentMessage {
            let mut monitor = serde_json::json!({"id":"bash_7","description":"team chat","eventCount":1,"kinds":["line"]});
            if human_input {
                monitor["humanInput"] = true.into();
            }
            AgentMessage::Custom(CustomAgentMessage::Custom(
                serde_json::from_value(serde_json::json!({
                    "role": "custom",
                    "customType": crate::continuation::MONITOR_NOTIFICATION_CUSTOM_TYPE,
                    "content": "<system-reminder>Monitor event(team chat): can you also check the logs?</system-reminder>",
                    "display": false,
                    "details": {"monitors": [monitor]},
                    "timestamp": 1
                }))
                .unwrap(),
            ))
        }
        struct Harness {
            reference: crate::types::GoalStoreRef,
            runtime: Arc<GoalRuntime>,
            owner: Arc<GoalDelivery>,
            capture: Arc<Capture>,
            branch: Arc<Branch>,
            context: ExtensionContext,
            session: maho_core::agent_session::AgentSession,
            _dir: tempfile::TempDir,
        }
        impl Harness {
            async fn start() -> Self {
                let dir = tempfile::tempdir().unwrap();
                let reference = crate::types::GoalStoreRef {
                    base_dir: dir.path().into(),
                    thread_id: "s".into(),
                };
                let stored = reference.clone();
                let resolver: crate::accounting_hooks::GoalStoreReference =
                    Arc::new(move |_| stored.clone());
                let runtime = Arc::new(GoalRuntime::new(resolver.clone(), Arc::new(|| 0.0)));
                let capture = Arc::new(Capture::new());
                let transport = ExtensionRuntime::default();
                transport.bind(capture.clone());
                let api = ExtensionApi::new(
                    LoadedExtension::new("goal", "/tmp".into(), Default::default()),
                    Default::default(),
                    Default::default(),
                    transport,
                );
                let owner = Arc::new(GoalDelivery::new(
                    runtime.clone(),
                    resolver,
                    Arc::new(|| 0.0),
                    &api,
                ));
                let mut context = crate::test_context::context();
                let session = crate::test_context::bind_session(&mut context);
                context.has_ui = false;
                let branch = Arc::new(Branch {
                    entries: Mutex::new(Vec::new()),
                    actions: session.extension_context_actions(),
                });
                context.session_manager = branch.clone();
                crate::store::create_goal(&reference, "Keep working", None, 0)
                    .await
                    .unwrap();
                Self {
                    reference,
                    runtime,
                    owner,
                    capture,
                    branch,
                    context,
                    session,
                    _dir: dir,
                }
            }
            async fn dispatch(&self, event: ExtensionEvent) {
                let goal = self.runtime.event(&event, &self.context).await.unwrap();
                self.owner
                    .event(&event, &self.context, goal.as_ref())
                    .await
                    .unwrap();
            }
            async fn turn(&self, messages: Vec<AgentMessage>) {
                self.dispatch(ExtensionEvent::AgentStart).await;
                let last = messages
                    .iter()
                    .rev()
                    .find_map(AgentMessage::as_assistant)
                    .unwrap();
                self.branch.entries.lock().unwrap().push(SessionEntry {
                    id: "a".into(),
                    parent_id: None,
                    timestamp: String::new(),
                    kind: "message".into(),
                    data: serde_json::json!({"message": last}),
                });
                self.dispatch(ExtensionEvent::AgentEnd {
                    messages,
                    aborted: Some(false),
                    abort_source: None,
                    will_retry: Some(false),
                })
                .await;
            }
            fn sent(&self) -> usize {
                self.capture.messages.lock().unwrap().len()
            }
            fn goal(&self) -> Goal {
                crate::store::read_goal(&self.reference).unwrap().unwrap()
            }
            async fn finish(self) {
                self.dispatch(ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                    closed: false,
                    reason: SessionReason::Quit,
                    target_session_file: None,
                    signal: None,
                }))
                .await;
                self.session.dispose().await;
            }
        }
        const LIMIT: usize = crate::continuation::GOAL_NO_PROGRESS_CONTINUATION_LIMIT as usize;
        const IDLE_STREAK: usize = crate::continuation::GOAL_IDLE_REPLY_STREAK as usize;
        fn assert_blocked_no_progress(goal: &Goal) {
            assert_eq!(goal.status, GoalStatus::Blocked);
            assert_eq!(
                goal.blocked_reason.as_deref(),
                Some(crate::continuation_recovery::NO_PROGRESS_BLOCKED_REASON)
            );
        }
        /// #5160: varied tool-less narration stops at the idle-reply guard, long before the no-progress guard, and
        /// pauses the goal (`continuation_stopped_at`) instead of blocking it.
        #[tokio::test]
        async fn stops_a_varied_narration_loop_with_no_tool_use_at_the_idle_reply_guard() {
            let harness = Harness::start().await;
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
            let captured = seen.clone();
            let _subscription = harness.owner.api.events.on(
                "goal_continuation_guard_tripped",
                std::sync::Arc::new(move |data| captured.lock().unwrap().push(data.clone())),
            );
            for index in 1..=LIMIT + 1 {
                harness
                    .turn(narration(&format!("still thinking about it, take {index}")))
                    .await;
            }
            assert_eq!(harness.sent(), IDLE_STREAK - 1);
            let goal = harness.goal();
            assert_eq!(goal.status, GoalStatus::Active);
            assert!(goal.continuation_stopped_at.is_some());
            assert_eq!(goal.blocked_reason, None);
            assert!(
                seen.lock()
                    .unwrap()
                    .iter()
                    .any(|data| data["reason"] == "idle")
            );
            harness.finish().await;
        }
        #[tokio::test]
        async fn never_stops_a_session_that_keeps_making_real_edits() {
            let harness = Harness::start().await;
            let turns = LIMIT + 20;
            for index in 1..=turns {
                harness.turn(edit_turn(index)).await;
            }
            assert_eq!(harness.sent(), turns);
            let goal = harness.goal();
            assert_eq!(goal.status, GoalStatus::Active);
            assert_eq!(goal.no_progress_continuations, Some(1));
            harness.finish().await;
        }
        #[tokio::test]
        async fn stops_tool_loops_that_fail_or_only_vary_noise_at_the_guard() {
            for loop_turn in [
                same_failing_test_turn as fn(usize) -> Vec<AgentMessage>,
                swallowed_exit_with_counter_arg_turn,
            ] {
                let harness = Harness::start().await;
                for index in 1..=LIMIT + 1 {
                    harness.turn(loop_turn(index)).await;
                }
                assert_eq!(harness.sent(), LIMIT);
                assert_blocked_no_progress(&harness.goal());
                harness.finish().await;
            }
        }
        #[tokio::test]
        async fn keeps_counting_a_poll_whose_build_counter_advances_as_progress() {
            let harness = Harness::start().await;
            let turns = LIMIT + 20;
            for index in 1..=turns {
                harness.turn(advancing_poll_turn(index)).await;
            }
            assert_eq!(harness.sent(), turns);
            assert_eq!(harness.goal().status, GoalStatus::Active);
            harness.finish().await;
        }
        #[tokio::test]
        async fn human_input_monitor_delivery_resets_the_guard_and_machine_status_does_not() {
            let harness = Harness::start().await;
            for index in 1..LIMIT {
                harness.turn(same_failing_test_turn(index)).await;
            }
            assert_eq!(
                harness.goal().no_progress_continuations,
                Some(LIMIT as u64 - 1)
            );
            let mut human = vec![monitor_notification(true)];
            human.extend(narration("on it, checking the logs"));
            harness.turn(human).await;
            let goal = harness.goal();
            assert_eq!(goal.status, GoalStatus::Active);
            assert_eq!(goal.no_progress_continuations, Some(1));
            assert_eq!(goal.unattended_continuations, Some(1));
            harness.finish().await;

            let harness = Harness::start().await;
            for index in 1..LIMIT {
                harness.turn(same_failing_test_turn(index)).await;
            }
            let mut machine = vec![monitor_notification(false)];
            machine.extend(narration("build is still running"));
            harness.turn(machine).await;
            assert_eq!(harness.goal().no_progress_continuations, Some(LIMIT as u64));
            harness.turn(narration("still waiting on the build")).await;
            assert_blocked_no_progress(&harness.goal());
            harness.finish().await;
        }
        /// senpi ea2d418a8d (#10156): the stale check compares the todo counts and the closing text, and a first
        /// tool turn only seeds the progress guard, so a turn that edited a file must still go on; the same edit
        /// with the same outcome is nothing new.
        #[tokio::test]
        async fn a_first_turn_that_edits_a_file_is_not_stale_behind_the_idle_turn_before() {
            const CLOSING: &str = "Continuing.";
            let edit_turn_closing = |turn: usize| {
                let serde_json::Value::Object(arguments) = serde_json::json!({
                    "path": format!("src/step-{turn}.ts"),
                    "newText": format!("export const step = {turn};")
                }) else {
                    panic!("arguments must be an object")
                };
                let call = maho_ai::providers::faux::faux_assistant_message(
                    vec![maho_ai::providers::faux::faux_tool_call(
                        "edit",
                        arguments,
                        Some("call"),
                    )],
                    maho_ai::providers::faux::FauxAssistantMessageOptions {
                        stop_reason: Some(StopReason::ToolUse),
                        ..Default::default()
                    },
                );
                let result: maho_ai::types::ToolResultMessage =
                    serde_json::from_value(serde_json::json!({
                        "role": "toolResult", "toolCallId": "call", "toolName": "edit",
                        "content": [{"type": "text", "text": format!("Edited src/step-{turn}.ts")}],
                        "isError": false, "timestamp": 0
                    }))
                    .unwrap();
                let mut messages = vec![
                    AgentMessage::Llm(Message::Assistant(std::sync::Arc::new(call))),
                    AgentMessage::Llm(Message::ToolResult(result)),
                ];
                messages.extend(narration(CLOSING));
                messages
            };
            let harness = Harness::start().await;
            harness.turn(narration(CLOSING)).await;
            assert_eq!(harness.sent(), 1);

            harness.turn(edit_turn_closing(1)).await;
            assert_eq!(
                harness.sent(),
                2,
                "a first tool turn is new work, not a stale signature"
            );
            assert_eq!(harness.goal().continuation_stopped_at, None);

            harness.turn(edit_turn_closing(1)).await;
            assert_eq!(
                harness.sent(),
                2,
                "the same edit with the same outcome is nothing new"
            );
            assert_eq!(
                harness
                    .goal()
                    .continuation_stopped_detail
                    .map(|detail| detail.reason),
                Some("stale".into())
            );
            harness.finish().await;
        }
    }
    /// Port of regressions/5160-goal-idle-reply-loop.test.ts cases added with senpi a451f43b48: a goal parked
    /// on a still-pending ask-user question pauses after two wake windows instead of waking the model again
    /// every window, and resumes when the person sends a message.
    mod ask_user_wait {
        use super::*;
        use maho_agent::types::AgentMessage;
        use maho_ai::types::{Message, StopReason};
        use maho_ext_api::{
            ExtensionContextActions, ExtensionRuntime, LoadedExtension, SessionEntry,
            SessionManager, SessionReason, SessionShutdownEvent, ToolSessionManager,
        };

        /// Timer wakes a still-pending question may cause before the goal pauses; a literal so a wrong
        /// constant fails here too, not only in the verdict unit test.
        const ASK_USER_WAIT_WAKE_LIMIT: usize = 2;
        /// Reworded "I need your input" replies to wakes on a pending question.
        const ASK_REPLIES: [&str; 3] = [
            "I still need your input on which database to use before I can continue.",
            "Waiting on your answer about the database choice; nothing else I can do meanwhile.",
            "Your database decision is still open, so I'm holding here.",
        ];
        /// A clock the test moves to the armed wait's due time, so the deadline fires without a real sleep.
        struct Clock(std::sync::atomic::AtomicU64);
        impl Clock {
            fn now(&self) -> f64 {
                self.0.load(std::sync::atomic::Ordering::SeqCst) as f64
            }
            fn set(&self, ms: f64) {
                self.0.store(ms as u64, std::sync::atomic::Ordering::SeqCst);
            }
        }
        struct Branch {
            entries: Mutex<Vec<SessionEntry>>,
            actions: Arc<dyn ExtensionContextActions>,
        }
        impl ToolSessionManager for Branch {
            fn session_id(&self) -> &str {
                "ask-user-wait"
            }
            fn session_file(&self) -> Option<&std::path::Path> {
                None
            }
        }
        impl SessionManager for Branch {
            fn get_entries(&self) -> Vec<SessionEntry> {
                self.entries.lock().unwrap().clone()
            }
            fn get_branch(&self) -> Vec<SessionEntry> {
                self.entries.lock().unwrap().clone()
            }
            fn get_leaf_id(&self) -> Option<String> {
                None
            }
            fn get_session_name(&self) -> Option<String> {
                None
            }
            fn extension_context_actions(&self) -> Option<&dyn ExtensionContextActions> {
                Some(self.actions.as_ref())
            }
        }
        fn narration(text: &str) -> Vec<AgentMessage> {
            vec![AgentMessage::Llm(Message::Assistant(std::sync::Arc::new(
                maho_ai::providers::faux::faux_assistant_message(text, Default::default()),
            )))]
        }
        /// A turn with a new tool effect: the no-progress guard's definition of work done between wakes.
        fn progress_turn(turn: usize) -> Vec<AgentMessage> {
            let serde_json::Value::Object(arguments) = serde_json::json!({
                "path": format!("src/step-{turn}.ts"),
                "newText": format!("export const step = {turn};")
            }) else {
                panic!("arguments must be an object")
            };
            let call = maho_ai::providers::faux::faux_assistant_message(
                vec![maho_ai::providers::faux::faux_tool_call(
                    "edit",
                    arguments,
                    Some("call"),
                )],
                maho_ai::providers::faux::FauxAssistantMessageOptions {
                    stop_reason: Some(StopReason::ToolUse),
                    ..Default::default()
                },
            );
            let result: maho_ai::types::ToolResultMessage =
                serde_json::from_value(serde_json::json!({
                    "role": "toolResult", "toolCallId": "call", "toolName": "edit",
                    "content": [{"type": "text", "text": format!("Edited src/step-{turn}.ts")}],
                    "isError": false, "timestamp": 0
                }))
                .unwrap();
            let mut messages = vec![
                AgentMessage::Llm(Message::Assistant(std::sync::Arc::new(call))),
                AgentMessage::Llm(Message::ToolResult(result)),
            ];
            messages.extend(narration(&format!(
                "step {turn}: looked at the result again"
            )));
            messages
        }
        struct Harness {
            reference: crate::types::GoalStoreRef,
            runtime: Arc<GoalRuntime>,
            owner: Arc<GoalDelivery>,
            capture: Arc<Capture>,
            branch: Arc<Branch>,
            context: ExtensionContext,
            session: maho_core::agent_session::AgentSession,
            ui: Arc<crate::test_context::Ui>,
            clock: Arc<Clock>,
            tripped: Arc<Mutex<Vec<serde_json::Value>>>,
            _subscription: maho_ext_api::BusSubscription,
            _dir: tempfile::TempDir,
        }
        impl Harness {
            /// A goal active on a pending question, set up as `waitOnPendingQuestion` does: the ask-user
            /// question is the only live wake source, and the goal's wait is the question's own idle window.
            async fn start() -> Self {
                let dir = tempfile::tempdir().unwrap();
                let reference = crate::types::GoalStoreRef {
                    base_dir: dir.path().into(),
                    thread_id: "s".into(),
                };
                let stored = reference.clone();
                let resolver: crate::accounting_hooks::GoalStoreReference =
                    Arc::new(move |_| stored.clone());
                let clock = Arc::new(Clock(std::sync::atomic::AtomicU64::new(2000)));
                let now: Arc<dyn Fn() -> f64 + Send + Sync> = {
                    let clock = clock.clone();
                    Arc::new(move || clock.now())
                };
                let runtime = Arc::new(GoalRuntime::new(resolver.clone(), now.clone()));
                runtime.set_owner();
                let capture = Arc::new(Capture::new());
                let transport = ExtensionRuntime::default();
                transport.bind(capture.clone());
                let api = ExtensionApi::new(
                    LoadedExtension::new("goal", "/tmp".into(), Default::default()),
                    Default::default(),
                    Default::default(),
                    transport,
                );
                let owner = Arc::new(GoalDelivery::new(
                    runtime.clone(),
                    resolver,
                    now.clone(),
                    &api,
                ));
                let tripped = Arc::new(Mutex::new(Vec::new()));
                let seen = tripped.clone();
                let subscription = api.events.on(
                    "goal_continuation_guard_tripped",
                    Arc::new(move |data| seen.lock().unwrap().push(data.clone())),
                );
                let ui = Arc::new(crate::test_context::Ui::default());
                let mut context = crate::test_context::context();
                let session = crate::test_context::bind_session(&mut context);
                context.ui = ui.clone();
                let branch = Arc::new(Branch {
                    entries: Mutex::new(Vec::new()),
                    actions: session.extension_context_actions(),
                });
                context.session_manager = branch.clone();
                let goal = crate::store::create_goal(&reference, "Keep working", None, 0)
                    .await
                    .unwrap();
                runtime.monitor.lock().unwrap().sync_goal(Some(&goal));
                runtime.start_channels(&api.events, &context).await.unwrap();
                api.events.emit(
                    "wake_source_state",
                    &serde_json::json!({
                        "source": "ask-user",
                        "activeCount": 1,
                        "items": [{"id": "q-database", "description": "Pick a database"}]
                    }),
                );
                Self {
                    reference,
                    runtime,
                    owner,
                    capture,
                    branch,
                    context,
                    session,
                    ui,
                    clock,
                    tripped,
                    _subscription: subscription,
                    _dir: dir,
                }
            }
            fn monitor(
                &self,
            ) -> std::sync::MutexGuard<'_, crate::monitor_continuation::MonitorAwareGoalContinuation>
            {
                self.runtime.monitor.lock().unwrap()
            }
            fn goal(&self) -> Goal {
                crate::store::read_goal(&self.reference).unwrap().unwrap()
            }
            fn sent(&self) -> usize {
                self.capture.messages.lock().unwrap().len()
            }
            fn entries(&self) -> Vec<(String, Option<serde_json::Value>)> {
                self.capture.entries.lock().unwrap().clone()
            }
            fn notices(&self) -> Vec<String> {
                self.ui.notices.lock().unwrap().clone()
            }
            async fn dispatch(&self, event: ExtensionEvent) {
                let goal = self.runtime.event(&event, &self.context).await.unwrap();
                self.owner
                    .event(&event, &self.context, goal.as_ref())
                    .await
                    .unwrap();
            }
            async fn turn(&self, messages: Vec<AgentMessage>) {
                self.dispatch(ExtensionEvent::AgentStart).await;
                let last = messages
                    .iter()
                    .rev()
                    .find_map(AgentMessage::as_assistant)
                    .unwrap();
                self.branch.entries.lock().unwrap().push(SessionEntry {
                    id: "a".into(),
                    parent_id: None,
                    timestamp: String::new(),
                    kind: "message".into(),
                    data: serde_json::json!({"message": last}),
                });
                self.dispatch(ExtensionEvent::AgentEnd {
                    messages,
                    aborted: Some(false),
                    abort_source: None,
                    will_retry: Some(false),
                })
                .await;
            }
            /// Lets the armed monitor wait come due as its deadline timer does, so the delivery owner takes it
            /// and admits or denies the continuation.
            async fn fire_armed_wait(&self) {
                let due_at_ms = self
                    .monitor()
                    .armed_timer
                    .expect("a goal parked on a pending question arms a monitor wait")
                    .due_at_ms;
                self.clock.set(due_at_ms);
                self.owner
                    .event(
                        &ExtensionEvent::AgentSettled {
                            fallback_exhausted: None,
                        },
                        &self.context,
                        None,
                    )
                    .await
                    .unwrap();
            }
            /// Asks the question, then lets the wake deadline pass `wakes` times; the model answers every wake
            /// with a reworded "still need your input" reply.
            async fn wait_on_pending_question(&self, wakes: usize) {
                self.turn(narration("I need your input: which database should I use?"))
                    .await;
                assert_eq!(
                    self.monitor().scheduled_continuation(),
                    Some(crate::wait_progress::GoalWaitKind::Monitor),
                    "a pending question parks the goal on its monitor wait"
                );
                for index in 0..wakes {
                    let reply = ASK_REPLIES[index % ASK_REPLIES.len()];
                    self.fire_armed_wait().await;
                    self.turn(narration(reply)).await;
                }
            }
            async fn finish(self) {
                self.runtime
                    .event(
                        &ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                            closed: false,
                            reason: SessionReason::Quit,
                            target_session_file: None,
                            signal: None,
                        }),
                        &self.context,
                    )
                    .await
                    .unwrap();
                self.session.dispose().await;
            }
        }

        #[tokio::test]
        async fn pauses_a_goal_parked_on_a_still_pending_question_instead_of_waking_it_a_third_time()
         {
            let harness = Harness::start().await;
            harness
                .wait_on_pending_question(ASK_USER_WAIT_WAKE_LIMIT)
                .await;
            assert_eq!(harness.sent(), ASK_USER_WAIT_WAKE_LIMIT);

            harness.fire_armed_wait().await;
            assert_eq!(
                harness.monitor().scheduled_continuation(),
                None,
                "a pause re-arms no wait"
            );
            // Nothing is re-armed: hours later the model has still not been woken again.
            for _ in 0..8 {
                harness
                    .owner
                    .event(
                        &ExtensionEvent::AgentSettled {
                            fallback_exhausted: None,
                        },
                        &harness.context,
                        None,
                    )
                    .await
                    .unwrap();
            }

            assert_eq!(harness.sent(), ASK_USER_WAIT_WAKE_LIMIT);
            let paused = harness.goal();
            assert_eq!(paused.status, GoalStatus::Active);
            assert!(paused.continuation_stopped_at.is_some());
            assert_eq!(
                paused
                    .continuation_stopped_detail
                    .as_ref()
                    .map(|detail| detail.reason.as_str()),
                Some("awaiting-input")
            );
            assert_eq!(paused.blocked_reason, None);
            let tripped = harness.tripped.lock().unwrap().clone();
            assert_eq!(tripped.len(), 1);
            assert_eq!(tripped[0]["reason"], "awaiting-input");
            let entries = harness.entries();
            assert!(entries.iter().any(|(kind, data)| {
                kind == "goal-continuation-stopped"
                    && data
                        .as_ref()
                        .and_then(|data| data.get("reason"))
                        .and_then(serde_json::Value::as_str)
                        == Some("awaiting-input")
            }));
            assert!(entries.iter().any(|(kind, data)| {
                kind == "engine-paused"
                    && data
                        .as_ref()
                        .and_then(|data| data.get("reason"))
                        .and_then(serde_json::Value::as_str)
                        == Some("goal-awaiting-input")
            }));
            assert!(
                harness
                    .notices()
                    .iter()
                    .any(|notice| notice
                        == crate::lifecycle_helpers::GOAL_AWAITING_INPUT_STOP_NOTICE),
                "{:?}",
                harness.notices()
            );
            harness.finish().await;
        }

        /// senpi d43c3359ac (3007): an old monitor snapshot held across an awaiting-input stop must send nothing.
        #[tokio::test]
        async fn rejects_an_old_monitor_wake_after_a_question_has_paused_the_stored_goal() {
            let harness = Harness::start().await;
            harness
                .wait_on_pending_question(ASK_USER_WAIT_WAKE_LIMIT)
                .await;
            let stale_active = harness.goal();
            harness.fire_armed_wait().await;
            let paused = harness.goal();
            assert_eq!(
                paused
                    .continuation_stopped_detail
                    .as_ref()
                    .map(|detail| detail.reason.as_str()),
                Some("awaiting-input")
            );

            let stale_input = crate::continuation::GoalContinuationInput {
                goal: Some(&stale_active),
                is_idle: true,
                has_pending_messages: false,
                path: crate::continuation::GoalContinuationPath::MonitorDelayed,
                last_stop_reason: Some(StopReason::Stop),
                last_turn_was_malformed_tool_use: false,
                consecutive_continuations: stale_active.consecutive_continuations.unwrap_or(0),
                last_continuation_signature: stale_active.last_continuation_signature.as_deref(),
                current_signature: Some("stale-wake-signature"),
                new_tool_effect: false,
                consecutive_length_recoveries: 0,
                recent_normalized_output_hashes: &[],
                idle_reply_streak: 0,
                ask_user_wait_wakes: 0,
                toolless_continuation_streak: 0,
                continuation_pending: false,
                last_turn_stuck_on_context_overflow: false,
                limit_wait: false,
                wait_look: false,
            };
            let recorded = crate::lifecycle_helpers::admit_and_queue_goal_continuation(
                &harness.owner.api,
                &harness.reference,
                &stale_input,
                10,
                || {},
                |_| "stale".into(),
            )
            .await
            .unwrap();
            assert!(recorded.is_none());
            harness
                .owner
                .queue_limit_wait(
                    &harness.context,
                    &stale_active,
                    crate::continuation::GoalContinuationPath::MonitorDelayed,
                    false,
                    Some(270_000.0),
                )
                .await
                .unwrap();
            assert_eq!(
                harness.monitor().answering_wait_check_ms,
                None,
                "a denied timed look leaves no answer for the next turn"
            );
            assert_eq!(harness.sent(), ASK_USER_WAIT_WAKE_LIMIT);
            assert_eq!(harness.goal(), paused);
            harness.finish().await;
        }

        #[tokio::test]
        async fn resumes_a_goal_paused_on_a_pending_question_when_the_person_sends_a_message() {
            let harness = Harness::start().await;
            harness
                .wait_on_pending_question(ASK_USER_WAIT_WAKE_LIMIT)
                .await;
            harness.fire_armed_wait().await;
            assert!(harness.goal().continuation_stopped_at.is_some());

            // What an accepted direct message does (`DirectInputLifecycle.onDisposition`), then the user's own
            // turn. The question is still open, so the goal parks on it again with a fresh wake count.
            let sent_before_resume = harness.sent();
            let reset = crate::store::reset_continuation_streak(&harness.reference, true)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(reset.continuation_stopped_at, None);
            {
                let mut monitor = harness.monitor();
                monitor.note_user_prompt();
                monitor.sync_goal(Some(&reset));
            }
            harness
                .turn(narration("Noted, I'll wait for your database pick."))
                .await;
            // The person's turn keeps the user grace (d634b9b2fc); with the question still live the grace
            // re-parks on the monitor wait instead of re-prompting.
            let monitor_due_ms = {
                let mut monitor = harness.monitor();
                assert_eq!(
                    monitor.scheduled_continuation(),
                    Some(crate::wait_progress::GoalWaitKind::UserGrace)
                );
                let grace_due_ms = monitor.armed_timer.expect("armed grace").due_at_ms;
                assert!(
                    monitor
                        .take_due_continuation(grace_due_ms, true, false)
                        .is_none()
                );
                assert_eq!(
                    monitor.scheduled_continuation(),
                    Some(crate::wait_progress::GoalWaitKind::Monitor)
                );
                monitor.armed_timer.expect("re-parked wait").due_at_ms
            };
            harness.clock.set(monitor_due_ms);
            harness
                .owner
                .event(
                    &ExtensionEvent::AgentSettled {
                        fallback_exhausted: None,
                    },
                    &harness.context,
                    None,
                )
                .await
                .unwrap();

            assert_eq!(harness.sent(), sent_before_resume + 1);
            assert_eq!(harness.goal().continuation_stopped_at, None);
            harness.finish().await;
        }

        #[tokio::test]
        async fn keeps_waking_a_goal_that_does_new_work_between_wakes_on_a_pending_question() {
            let harness = Harness::start().await;
            harness
                .turn(narration("I need your input: which database should I use?"))
                .await;
            let wakes = ASK_USER_WAIT_WAKE_LIMIT + 2;
            for index in 1..=wakes {
                harness.fire_armed_wait().await;
                harness.turn(progress_turn(index)).await;
            }

            assert_eq!(harness.sent(), wakes);
            let goal = harness.goal();
            assert_eq!(goal.status, GoalStatus::Active);
            assert_eq!(goal.continuation_stopped_at, None);
            assert!(harness.tripped.lock().unwrap().is_empty());
            harness.finish().await;
        }
        #[tokio::test]
        async fn a_lanes_parked_wait_restores_its_report_grace() {
            let harness = Harness::start().await;
            let goal = harness.goal();
            harness.owner.api.events.emit(
                "wake_source_state",
                &serde_json::json!({"source":"ask-user","activeCount":0,"items":[]}),
            );
            harness.owner.api.events.emit(
                "wake_source_state",
                &serde_json::json!({"source":"senpi-task","activeCount":1,"kind":"children"}),
            );
            {
                let mut monitor = harness.monitor();
                monitor.sync_goal(Some(&goal));
                monitor.set_goal_wake_mode(crate::goal_wake::GoalWakeMode::Lanes, false);
                assert!(
                    monitor
                        .rearm_monitor_backstop(
                            &goal,
                            None,
                            harness.clock.now(),
                            Some(270.0),
                            30_000.0,
                            None,
                        )
                        .is_none()
                );
                assert!(monitor.goal_wake_state().parked);
            }
            harness.owner.record_parked_wait(&goal).unwrap();
            let entries = harness.entries();
            let (custom_type, data) = entries
                .iter()
                .rev()
                .find(|(custom_type, _)| {
                    custom_type == crate::parked_wait::GOAL_WAIT_PARKED_ENTRY_TYPE
                })
                .cloned()
                .expect("the lanes wait is recorded");
            harness.branch.entries.lock().unwrap().push(SessionEntry {
                id: "parked".into(),
                parent_id: None,
                timestamp: String::new(),
                kind: "custom".into(),
                data: serde_json::json!({"customType": custom_type, "data": data}),
            });
            // A new host: the monitor state starts empty while the session stays in lanes mode.
            *harness.monitor() =
                crate::monitor_continuation::MonitorAwareGoalContinuation::default();
            {
                let mut monitor = harness.monitor();
                monitor.set_goal_wake_mode(crate::goal_wake::GoalWakeMode::Lanes, false);
            }
            let restored = harness
                .owner
                .restore_parked_wait(&harness.context, &goal)
                .await
                .unwrap();
            assert!(restored, "the lanes wait is restored");
            {
                let monitor = harness.monitor();
                assert!(monitor.armed_timer.is_none());
                assert!(monitor.suppressed_monitor_wait);
                let report = monitor
                    .report_timer
                    .expect("a restored lanes wait still gives its sources the report grace");
                assert_eq!(
                    report.due_at_ms,
                    harness.clock.now() + crate::cache_warm::GOAL_REPORT_GRACE_MS
                );
            }
            harness.finish().await;
        }
        #[tokio::test]
        async fn a_parked_wait_whose_sources_drained_before_restore_keeps_the_loss_notice() {
            let harness = Harness::start().await;
            let goal = harness.goal();
            harness.owner.api.events.emit(
                "wake_source_state",
                &serde_json::json!({"source":"ask-user","activeCount":0,"items":[]}),
            );
            harness.owner.api.events.emit(
                "wake_source_state",
                &serde_json::json!({"source":"terminal-monitors","activeCount":1}),
            );
            {
                let mut monitor = harness.monitor();
                monitor.sync_goal(Some(&goal));
                monitor
                    .rearm_monitor_backstop(&goal, None, harness.clock.now(), None, 30_000.0, None)
                    .unwrap();
            }
            harness.owner.record_parked_wait(&goal).unwrap();
            let entries = harness.entries();
            let (custom_type, data) = entries
                .iter()
                .rev()
                .find(|(custom_type, _)| {
                    custom_type == crate::parked_wait::GOAL_WAIT_PARKED_ENTRY_TYPE
                })
                .cloned()
                .expect("the wait is recorded");
            harness.branch.entries.lock().unwrap().push(SessionEntry {
                id: "parked".into(),
                parent_id: None,
                timestamp: String::new(),
                kind: "custom".into(),
                data: serde_json::json!({"customType": custom_type, "data": data}),
            });
            *harness.monitor() =
                crate::monitor_continuation::MonitorAwareGoalContinuation::default();
            // The awaited source and an unrelated one both report `0` before restore runs.
            harness.owner.api.events.emit(
                "wake_source_state",
                &serde_json::json!({"source":"terminal-monitors","activeCount":0}),
            );
            harness.owner.api.events.emit(
                "wake_source_state",
                &serde_json::json!({"source":"custom","activeCount":0}),
            );
            let restored = harness
                .owner
                .restore_parked_wait(&harness.context, &goal)
                .await
                .unwrap();
            assert!(!restored, "no live channel is left to wait on");
            let verdict = crate::monitor_continuation_types::ContinuingGoalContinuationVerdict {
                prompt: crate::continuation::ContinuationPrompt::Full,
                stall_notice: false,
            };
            let content = {
                let mut monitor = harness.monitor();
                assert!(
                    monitor.armed_timer.is_none()
                        && monitor.report_timer.is_none()
                        && monitor.channel_timer.is_none()
                );
                monitor.build_continuation_content(
                    &harness.owner.api,
                    &harness.context,
                    &goal,
                    verdict,
                    false,
                )
            };
            assert!(
                content.contains(
                    "terminal-monitors went from 1 to 0 live channels and delivered nothing."
                ),
                "{content}"
            );
            harness.finish().await;
        }
        #[tokio::test]
        async fn a_queued_timed_look_records_the_wait_for_the_next_turn() {
            let harness = Harness::start().await;
            let goal = harness.goal();
            harness.owner.api.events.emit(
                "wake_source_state",
                &serde_json::json!({"source":"ask-user","activeCount":0,"items":[]}),
            );
            harness
                .owner
                .queue_limit_wait(
                    &harness.context,
                    &goal,
                    crate::continuation::GoalContinuationPath::MonitorDelayed,
                    false,
                    Some(270_000.0),
                )
                .await
                .unwrap();
            assert_eq!(harness.sent(), 1);
            assert_eq!(harness.monitor().answering_wait_check_ms, Some(270_000.0));
            harness.finish().await;
        }
    }
    #[tokio::test]
    async fn restored_end_evaluates_lifecycle_facts_after_session_start_and_prioritizes_live_end() {
        use maho_ext_api::*;
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = crate::test_context::context();
        ctx.cwd = dir.path().into();
        ctx.agent_dir = dir.path().join("agent");
        let session = crate::test_context::bind_session(&mut ctx);
        ctx.goal_store_file = Some(dir.path().join("goal.json"));
        let reference_dir = dir.path().to_path_buf();
        let reference: crate::accounting_hooks::GoalStoreReference =
            Arc::new(move |_| crate::types::GoalStoreRef {
                base_dir: reference_dir.clone(),
                thread_id: "delivery-test".into(),
            });
        let store_ref = reference(&ctx);
        let created = crate::store::create_goal(&store_ref, "build parser", None, 100)
            .await
            .unwrap();
        let runtime = Arc::new(GoalRuntime::new(reference.clone(), Arc::new(|| 1000.0)));
        let transport = ExtensionRuntime::default();
        transport.bind(Arc::new(Capture::new()));
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", dir.path().into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        let delivery = Arc::new(GoalDelivery::new(
            runtime,
            reference.clone(),
            Arc::new(|| 1000.0),
            &api,
        ));
        delivery
            .event(
                &ExtensionEvent::SessionStart(SessionStartEvent {
                    sizes_only: false,
                    reason: SessionReason::Startup,
                    initial_model_provenance: None,
                    previous_session_file: None,
                    attended: None,
                }),
                &ctx,
                None,
            )
            .await
            .unwrap();

        let initial_facts = delivery.lifecycle.collect_facts().unwrap();
        assert_eq!(
            initial_facts.goal.as_ref().map(|g| g.id.as_str()),
            Some(created.id.as_str())
        );
        assert!(initial_facts.input.is_none());
        assert!(initial_facts.todo_outcome.is_none());

        let restored_end = maho_core::agent_abort_provenance::AgentEndEvent {
            messages: vec![maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::Assistant(Arc::new(
                    maho_ai::providers::faux::faux_assistant_message(
                        "Restored progress",
                        Default::default(),
                    ),
                )),
            )],
            will_retry: false,
            aborted: false,
            abort_source: None,
        };
        let restored_facts = delivery
            .lifecycle
            .collect_goal_lifecycle_facts(Some(&restored_end), None)
            .unwrap();
        assert!(restored_facts.input.is_some());
        let restored_input = restored_facts.input.unwrap();
        assert_eq!(restored_input.ended_by, "clean");

        let custom_goal = Goal {
            id: "override-goal".into(),
            status: GoalStatus::Active,
            ..created.clone()
        };
        let overridden_facts = delivery
            .lifecycle
            .collect_goal_lifecycle_facts(Some(&restored_end), Some(Some(&custom_goal)))
            .unwrap();
        assert_eq!(
            overridden_facts.goal.as_ref().map(|g| g.id.as_str()),
            Some("override-goal")
        );

        let live_end = maho_core::agent_abort_provenance::AgentEndEvent {
            messages: vec![maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::Assistant(Arc::new(
                    maho_ai::providers::faux::faux_assistant_message(
                        "Live end turn",
                        Default::default(),
                    ),
                )),
            )],
            will_retry: false,
            aborted: true,
            abort_source: Some(AbortSource::User),
        };
        delivery
            .event(
                &ExtensionEvent::AgentEnd {
                    messages: live_end.messages.clone(),
                    aborted: Some(true),
                    abort_source: Some(AbortSource::User),
                    will_retry: Some(false),
                },
                &ctx,
                None,
            )
            .await
            .unwrap();

        let live_facts = delivery
            .lifecycle
            .collect_goal_lifecycle_facts(Some(&restored_end), None)
            .unwrap();
        assert_eq!(live_facts.input.expect("live input").ended_by, "user-abort");
        assert!(live_facts.todo_outcome.is_some());

        delivery
            .event(
                &ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                    closed: false,
                    reason: SessionReason::Quit,
                    target_session_file: None,
                    signal: None,
                }),
                &ctx,
                None,
            )
            .await
            .expect("shutdown delivery");
        session.dispose().await;
    }

    /// senpi d5c7a6d8b: the /goal-wake command stores the mode for this session and reports its state.
    struct WakeSession {
        id: String,
        entries: Arc<Mutex<Vec<maho_ext_api::SessionEntry>>>,
        actions: Option<Arc<dyn maho_ext_api::ExtensionContextActions>>,
    }
    impl maho_ext_api::ToolSessionManager for WakeSession {
        fn session_id(&self) -> &str {
            &self.id
        }
        fn session_file(&self) -> Option<&std::path::Path> {
            None
        }
    }
    impl maho_ext_api::SessionManager for WakeSession {
        fn get_entries(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.entries.lock().unwrap().clone()
        }
        fn get_branch(&self) -> Vec<maho_ext_api::SessionEntry> {
            self.get_entries()
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
        fn extension_context_actions(&self) -> Option<&dyn maho_ext_api::ExtensionContextActions> {
            self.actions.as_deref()
        }
    }
    #[tokio::test]
    async fn goal_wake_command_stores_the_mode_and_reports_the_lanes_state() {
        use maho_ext_api::*;
        let dir = tempfile::tempdir().unwrap();
        let reference = crate::types::GoalStoreRef {
            base_dir: dir.path().into(),
            thread_id: "s".into(),
        };
        let stored = reference.clone();
        let resolver: crate::accounting_hooks::GoalStoreReference =
            Arc::new(move |_| stored.clone());
        let goal = crate::store::create_goal(&reference, "work", None, 0)
            .await
            .unwrap();
        let capture = Arc::new(Capture::new());
        let transport = ExtensionRuntime::default();
        transport.bind(capture.clone());
        let mut api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        crate::extension::GoalExtension {
            reference: resolver.clone(),
            now: Arc::new(|| 0.0),
        }
        .register(&mut api);
        let handler = api
            .registered
            .commands
            .iter()
            .find(|command| command.name == "goal-wake")
            .expect("goal-wake command is registered")
            .handler
            .clone();
        let entries = Arc::new(Mutex::new(Vec::new()));
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        context.session_manager = Arc::new(WakeSession {
            id: "goal-wake-session".into(),
            entries: entries.clone(),
            actions: Some(session.extension_context_actions()),
        });
        let ui = Arc::new(crate::test_context::Ui::default());
        context.ui = ui.clone();
        context.has_ui = true;

        handler("lanes", &context).await.unwrap();
        let appended = capture
            .entries
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("mode entry");
        assert_eq!(appended.0, crate::goal_wake::GOAL_WAKE_MODE_ENTRY_TYPE);
        let data = appended.1.expect("mode data");
        assert_eq!(data["version"], 1);
        assert_eq!(data["mode"], "lanes");
        assert_eq!(data["sessionId"], "goal-wake-session");
        assert!(
            ui.notices
                .lock()
                .unwrap()
                .iter()
                .any(|notice| notice.starts_with("Goal wake mode: lanes"))
        );
        // The host persists the entry: the next status read sees this session's mode.
        entries.lock().unwrap().push(SessionEntry {
            id: "mode".into(),
            parent_id: None,
            timestamp: "0".into(),
            kind: "custom".into(),
            data: serde_json::json!({"customType": appended.0, "data": data}),
        });
        ui.notices.lock().unwrap().clear();
        handler("status", &context).await.unwrap();
        let status = ui.notices.lock().unwrap().join("\n");
        assert!(status.contains("Goal wake mode: lanes"), "{status}");
        assert!(
            status.contains("Effective: default scheduling; no live child lanes."),
            "{status}"
        );
        assert!(status.contains("Monitor timer: not armed."), "{status}");
        // Unknown arguments show usage and never touch the goal.
        ui.notices.lock().unwrap().clear();
        handler("not-a-mode", &context).await.unwrap();
        assert!(
            ui.notices
                .lock()
                .unwrap()
                .iter()
                .any(|notice| notice.contains("Usage: /goal-wake"))
        );
        assert_eq!(crate::store::read_goal(&reference).unwrap(), Some(goal));
        // /goal-wake default stores the default again.
        handler("default", &context).await.unwrap();
        let last = capture
            .entries
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("mode entry");
        assert_eq!(last.1.expect("mode data")["mode"], "default");
    }
    #[tokio::test]
    async fn a_released_lanes_park_publishes_its_monitor_schedule() {
        use maho_ext_api::*;
        let dir = tempfile::tempdir().unwrap();
        let reference = crate::types::GoalStoreRef {
            base_dir: dir.path().into(),
            thread_id: "s".into(),
        };
        let stored = reference.clone();
        let resolver: crate::accounting_hooks::GoalStoreReference =
            Arc::new(move |_| stored.clone());
        let goal = crate::store::create_goal(&reference, "work", None, 0)
            .await
            .unwrap();
        let capture = Arc::new(Capture::new());
        let transport = ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            EventBus::default(),
            transport,
        );
        let owner = Arc::new(GoalDelivery::new(
            Arc::new(GoalRuntime::new(resolver.clone(), Arc::new(|| 0.0))),
            resolver,
            Arc::new(|| 0.0),
            &api,
        ));
        let mut context = crate::test_context::context();
        let session = crate::test_context::bind_session(&mut context);
        context.has_ui = false;
        let scheduled = Arc::new(Mutex::new(Vec::new()));
        let captured = scheduled.clone();
        let _subscription = api.events.on(
            crate::monitor_continuation::GOAL_CONTINUATION_SCHEDULED_EVENT,
            Arc::new(move |data| captured.lock().unwrap().push(data.clone())),
        );
        {
            let mut monitor = owner.runtime.monitor.lock().unwrap();
            monitor.sync_goal(Some(&goal));
            monitor.set_goal_wake_mode(crate::goal_wake::GoalWakeMode::Lanes, false);
            monitor.set_wake_source_report(
                "senpi-task",
                1.0,
                Some(&serde_json::json!({"source":"senpi-task","activeCount":1,"kind":"children"})),
                0.0,
                1_800_000.0,
            );
            assert!(
                monitor
                    .rearm_monitor_backstop(&goal, None, 0.0, Some(270.0), 1_800_000.0, None)
                    .is_none()
            );
            // A pending question ends the policy pause: its deadline owns the wait again.
            monitor.set_wake_source_report(
                "ask-user",
                1.0,
                Some(&serde_json::json!({"source":"ask-user","activeCount":1,"items":[{"id":"q","deadlineAtMs":1_800_000}]})),
                0.0,
                1_800_000.0,
            );
        }
        owner.reconcile(&context).await.unwrap();
        let published = scheduled.lock().unwrap().clone();
        assert_eq!(
            published.len(),
            1,
            "the released wait publishes its schedule once"
        );
        assert_eq!(published[0]["delayMs"], 1_800_000.0);
        assert!(
            !owner
                .runtime
                .monitor
                .lock()
                .unwrap()
                .goal_wake_state()
                .parked
        );
        session.dispose().await;
    }
}
