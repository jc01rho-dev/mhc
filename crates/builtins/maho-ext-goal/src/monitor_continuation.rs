use crate::goal_wake::{GoalWakeMode, GoalWakeState};
use crate::wait_progress::GoalWaitKind;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
pub const GOAL_CONTINUATION_SCHEDULED_EVENT: &str = "goal_continuation_scheduled";
pub const GOAL_CONTINUATION_RESUMED_EVENT: &str = "goal_continuation_resumed";
pub const GOAL_CONTINUATION_TIMER_STATE_EVENT: &str = "goal_continuation_timer_state";
pub const GOAL_MONITOR_STALL_EVENT: &str = "goal_monitor_continuation_stall";
/// A limit outlasted `GOAL_LIMIT_WAIT_WAKE_LIMIT` re-checks: the goal waits for input.
pub const GOAL_LIMIT_WAIT_PARKED_EVENT: &str = "goal_limit_wait_parked";
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeldTimer {
    pub kind: GoalWaitKind,
    pub remaining_ms: f64,
    pub held_at_ms: f64,
    pub total_ms: f64,
    pub drain_fire: bool,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ArmedTimer {
    pub kind: GoalWaitKind,
    pub due_at_ms: f64,
    pub total_ms: f64,
    pub drain_fire: bool,
}
#[derive(Default)]
/// What a tool-effect fingerprint proved: `progress` for the no-progress guard (a first sighting only
/// seeds it), `new_effect` for the idle-reply streak (a first real action is new).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolEffectRecord {
    pub progress: bool,
    pub new_effect: bool,
    /// The turn called something it had not called lately: reading the same thing again is not work.
    pub new_call: bool,
}

#[derive(Default)]
pub struct MonitorAwareGoalContinuation {
    goal: Option<crate::types::Goal>,
    pub scheduled_cache: Option<crate::cache_warm::GoalCacheWarmScheduleData>,
    cache_warm_iteration: f64,
    /// What the goal waits for: live, stalled and silent channels, and the notices the model must hear
    /// (senpi dbe3480ea).
    channels: crate::wait_channels::WaitChannels,
    pub armed_timer: Option<ArmedTimer>,
    /// The independent deadline retry, armable beside the primary wait so losing its callback cannot lose the
    /// deadline (senpi#4050). Armed one second after the primary wait's due time.
    pub deadline_timer: Option<ArmedTimer>,
    pub held_timer: Option<HeldTimer>,
    direct_input_holds: BTreeSet<String>,
    pub ended_turn_was_user_initiated: bool,
    pub ask_user_deadline_at_ms: Option<f64>,
    pub recent_normalized_output_hashes: Vec<String>,
    pub toolless_continuation_streak: u64,
    /// Unattended replies in a row that made no progress (#5160).
    pub idle_reply_streak: u64,
    /// Timer wakes in a row that fired only because a question to the user was still pending (#5160).
    pub ask_user_wait_wakes: u64,
    /// The next turn answers an admitted monitor-delayed continuation (a backstop or drain fire).
    pub awaiting_monitor_wake_reply: bool,
    recent_tool_effects: Vec<String>,
    /// Progress facts of the last clean agent_end (`afterAgentEnd`): a new tool effect, and a
    /// human-input monitor delivery. Todo progress needs the continuation signature, so the
    /// delivery owner combines these with it.
    pub last_turn_progress: (bool, bool),
    /// The last turn's tools did something they had not done lately (`#lastTurnNewToolEffect`).
    pub last_turn_new_tool_effect: bool,
    toolless_streak_goal_id: Option<String>,
    pub consecutive_length_recoveries: BTreeMap<String, u64>,
    pending_system_recovery: Option<PendingGoalRecovery>,
    pending_provider_recovery: Option<PendingGoalRecovery>,
    /// Consecutive provider-recovery continuations since the last agent_end (`#providerRetryAttempts`).
    provider_retry_attempts: u32,
    /// The delay the armed `providerRetry` timer was scheduled with (`#providerRetryDelayMs`).
    provider_retry_delay_ms: Option<f64>,
    /// Limit re-checks armed since the last turn that ended without a provider error (`#limitWakes`).
    limit_wakes: u32,
    /// The goal a limit that outlasted its re-checks just parked, until `take_limit_wait_parked` announces it.
    limit_wait_parked: Option<String>,
    /// `/goal-wake lanes`: periodic monitor turns are parked while a child lane is live (senpi d5c7a6d8b).
    goal_wake_mode: GoalWakeMode,
    /// A monitor wait this generation requested while the mode paused it.
    pub(crate) suppressed_monitor_wait: bool,
    /// The next timer look at a channel that stalled, went silent or went away.
    pub channel_timer: Option<ArmedTimer>,
    /// Ends the time the sources of a restored wait have to report.
    pub report_timer: Option<ArmedTimer>,
    /// How long an unconfigured wait lasts before its next re-check; None is the first re-check's delay.
    pub quiet_wait_ms: Option<f64>,
    /// The next turn answers a timer re-check of a wait; the value is how long that re-check waited.
    pub answering_wait_check_ms: Option<f64>,
    /// Tool calls of each recent turn, one entry per turn, so a turn with more calls than the
    /// window still fits in one slot and its calls are all remembered together.
    recent_tool_calls: VecDeque<Vec<String>>,
    /// A turn is running from here to `note_turn_ended`: it tells the model itself what its channels delivered.
    turn_running: bool,
    /// The backstop period the user configured, None when unset (the wait may then grow while it is quiet).
    configured_backstop: Option<f64>,
    /// The cache metrics of the last monitor schedule.
    last_cache: Option<crate::cache_warm::GoalCacheWarmMetrics>,
    /// A monitor schedule produced inside a wake-source report (a released policy park), for the
    /// delivery owner to publish, with whether its card is appended.
    pending_schedule: Option<(crate::cache_warm::GoalCacheWarmScheduleData, bool)>,
}
#[derive(Clone)]
pub struct PendingGoalRecovery {
    pub context: maho_ext_api::ExtensionContext,
    pub goal: crate::types::Goal,
    pub event: maho_core::agent_abort_provenance::AgentEndEvent,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeSourceChange {
    Drained,
    QuestionDeadlineChanged,
    CountsChanged,
}
pub struct DueGoalContinuation {
    pub goal: crate::types::Goal,
    pub path: crate::continuation::GoalContinuationPath,
    pub schedule: Option<crate::cache_warm::GoalCacheWarmScheduleData>,
    pub waited_ms: f64,
    pub drain_fire: bool,
    /// A timed look at a wait: its turn spends neither budget and answers a re-check (senpi dbe3480ea).
    pub wait_look: bool,
    /// The wait went on after a look that found nothing new.
    pub quiet: bool,
    /// How long the wait this continuation answers was scheduled for.
    pub delay_ms: f64,
}
pub fn publish_monitor_schedule(
    api: &maho_ext_api::ExtensionApi,
    schedule: &crate::cache_warm::GoalCacheWarmScheduleData,
    append_card: bool,
) -> Result<(), maho_ext_api::ExtensionFailure> {
    let data = serde_json::to_value(schedule)
        .map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))?;
    api.events.emit(GOAL_CONTINUATION_SCHEDULED_EVENT, &data);
    if append_card {
        let mut entry = data;
        entry["phase"] = "scheduled".into();
        api.append_entry(crate::cache_warm::GOAL_CACHE_WARMUP_ENTRY_TYPE, Some(entry))?;
    }
    Ok(())
}
pub fn publish_monitor_resume(
    api: &maho_ext_api::ExtensionApi,
    due: &DueGoalContinuation,
    wake_sources: &BTreeMap<String, f64>,
) -> Result<(), maho_ext_api::ExtensionFailure> {
    let Some(schedule) = &due.schedule else {
        return Ok(());
    };
    let mut data = serde_json::json!({"goalId":due.goal.id,"delayMs":schedule.delay_ms,"dueAtMs":schedule.due_at_ms,"waitedMs":due.waited_ms,"wakeCause":if due.drain_fire { "sources-drained" } else { "timer" },"iteration":schedule.iteration,"activeMonitorCount":wake_sources.values().sum::<f64>(),"wakeSources":wake_sources});
    if let Some(cache) = &schedule.cache {
        data["cache"] = serde_json::to_value(cache)
            .map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))?;
    }
    if due.quiet {
        data["quiet"] = serde_json::json!(true);
    }
    api.events.emit(GOAL_CONTINUATION_RESUMED_EVENT, &data);
    data["phase"] = "resumed".into();
    api.append_entry(crate::cache_warm::GOAL_CACHE_WARMUP_ENTRY_TYPE, Some(data))
}
/// The one notice a provider-limit park shows: when the goal resumes, in local time and as the exact instant
/// (senpi#3975).
pub fn provider_pause_notice(retry_at: i64) -> String {
    let instant = chrono::DateTime::from_timestamp_millis(retry_at)
        .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|| retry_at.to_string());
    format!(
        "Goal paused until {} ({instant}): the provider cannot serve before then. It resumes once at that time.",
        maho_core::credential_account_status::format_account_retry_time(retry_at)
    )
}
impl MonitorAwareGoalContinuation {
    pub fn build_continuation_content(
        &mut self,
        api: &maho_ext_api::ExtensionApi,
        context: &maho_ext_api::ExtensionContext,
        goal: &crate::types::Goal,
        verdict: crate::monitor_continuation_types::ContinuingGoalContinuationVerdict,
        timed_look: bool,
    ) -> String {
        let mut content = match verdict.prompt {
            crate::continuation::ContinuationPrompt::Minimal => {
                crate::prompt::build_truncation_recovery_prompt()
            }
            crate::continuation::ContinuationPrompt::Full => {
                crate::prompt::build_continuation_prompt_for(
                    goal,
                    context.model.as_ref().map(|model| model.id.as_str()),
                )
            }
        };
        let notices = self.channels.take_notices();
        if !notices.is_empty() {
            content = format!(
                "{}\n\n{content}",
                crate::prompt::build_goal_wait_notice(&notices)
            );
        } else if timed_look {
            content = format!(
                "{}\n\n{content}",
                crate::prompt::build_goal_wait_look_notice()
            );
        }
        if !verdict.stall_notice {
            return content;
        }
        let live_sources = self.channels.live();
        api.events.emit(GOAL_MONITOR_STALL_EVENT,&serde_json::json!({"goalId":goal.id,"consecutiveContinuations":self.toolless_continuation_streak,"toolless":true}));
        // A timed look may add one row, the model's own line.
        if !timed_look && context.has_ui {
            let detail = if live_sources.is_empty() {
                "without tool use".into()
            } else {
                format!("while {} channels stayed active", live_sources.join(", "))
            };
            context.ui.notify(&format!("Goal continuation repeated {} toolless turns {detail} - injected a stall check.",self.toolless_continuation_streak),maho_ext_api::NotificationType::Info);
        }
        format!(
            "{}\n\n{content}",
            crate::prompt::build_goal_stall_notice(
                self.toolless_continuation_streak,
                &live_sources
            )
        )
    }
    pub fn after_provider_failure(
        &mut self,
        context: &maho_ext_api::ExtensionContext,
        goal: Option<&crate::types::Goal>,
        event: &maho_core::agent_abort_provenance::AgentEndEvent,
    ) {
        self.note_continuation_started();
        self.pending_provider_recovery = None;
        self.cancel_suppressed_monitor_wait();
        self.sync_goal(goal);
        if let Some(goal) = goal.filter(|goal| goal.status == crate::types::GoalStatus::Active)
            && !event.will_retry
        {
            self.pending_provider_recovery = Some(PendingGoalRecovery {
                context: context.clone(),
                goal: goal.clone(),
                event: event.clone(),
            });
        }
    }
    pub fn after_system_abort(
        &mut self,
        context: &maho_ext_api::ExtensionContext,
        goal: Option<&crate::types::Goal>,
        event: &maho_core::agent_abort_provenance::AgentEndEvent,
        now: f64,
        backstop_seconds: Option<f64>,
        question_idle_ms: f64,
    ) -> Option<crate::cache_warm::GoalCacheWarmScheduleData> {
        self.note_continuation_started();
        self.pending_system_recovery = None;
        self.cancel_suppressed_monitor_wait();
        self.sync_goal(goal);
        let goal = goal.filter(|goal| goal.status == crate::types::GoalStatus::Active)?;
        if event.will_retry {
            return None;
        }
        if self.has_active_wake_sources() {
            let usage = crate::turn_usage::collect_assistant_usage(&event.messages);
            let cache = crate::cache_warm::estimate_cache_warm_metrics(
                context.model.as_ref(),
                &maho_ext_api::process_env::vars(),
                Some((usage.cache_read as f64, usage.cache_write as f64)),
            );
            return self.rearm_monitor_backstop(
                goal,
                None,
                now,
                backstop_seconds,
                question_idle_ms,
                cache,
            );
        }
        if crate::last_assistant_message::last_assistant_message(&event.messages)
            .is_some_and(|message| message.stop_reason == maho_ai::types::StopReason::Error)
        {
            self.pending_system_recovery = Some(PendingGoalRecovery {
                context: context.clone(),
                goal: goal.clone(),
                event: event.clone(),
            });
        }
        None
    }
    /// `afterAgentSettled`: a staged system recovery queues at once; a staged provider recovery
    /// first backs off so a provider that is certainly down is not hammered, and the goal is still
    /// there when it comes back (senpi#3264). The first retry is immediate unless the failure named
    /// the instant it frees up. A refusal for a usage or rate limit never retries sooner than the provider
    /// backoff, and a run whose fallback ladder ran out replaces the recovery altogether: every rung failed,
    /// so a continuation now would hit the same limits (senpi#3709, #4085).
    pub fn after_agent_settled(
        &mut self,
        now: f64,
        fallback_exhausted: Option<maho_ext_api::FallbackExhausted>,
    ) -> Option<(
        crate::continuation::GoalContinuationPath,
        PendingGoalRecovery,
    )> {
        // senpi#4050: an armed wait whose callback was declined while the session was busy stays recorded, so
        // the reconcile that follows settlement re-arms its timers and delivers it as soon as the run is idle.
        let system = self.pending_system_recovery.take();
        let provider = self.pending_provider_recovery.take();
        if let Some(exhausted) = fallback_exhausted {
            self.park_until_ladder_reset(exhausted.resume_at, now);
            return None;
        }
        if let Some(pending) = system
            .filter(|pending| pending.event.abort_source != Some(maho_ext_api::AbortSource::User))
        {
            return Some((
                crate::continuation::GoalContinuationPath::SystemRecovery,
                pending,
            ));
        }
        let pending = provider.filter(|pending| {
            pending.event.abort_source != Some(maho_ext_api::AbortSource::User)
        })?;
        self.provider_retry_attempts = self.provider_retry_attempts.saturating_add(1);
        let attempt = self.provider_retry_attempts;
        let retry_at =
            crate::provider_retry::provider_retry_at(&pending.event.messages, now as i64);
        let delay_ms =
            crate::provider_retry::provider_retry_delay_ms(attempt, retry_at, now as i64) as f64;
        let limited = crate::provider_retry::is_limit_refusal(&pending.event.messages);
        if limited || delay_ms > 0.0 {
            self.cancel_timer();
            if limited {
                if !self.arm_limit_wait(delay_ms, now) {
                    return None;
                }
            } else {
                self.provider_retry_delay_ms = Some(delay_ms);
                self.arm_timer(GoalWaitKind::ProviderRetry, delay_ms, delay_ms, false, now);
            }
            if let Some(retry_at) = retry_at
                && pending.context.has_ui
            {
                pending.context.ui.notify(
                    &provider_pause_notice(retry_at),
                    maho_ext_api::NotificationType::Info,
                );
            }
            return None;
        }
        Some((
            crate::continuation::GoalContinuationPath::ProviderRecovery,
            pending,
        ))
    }
    fn cancel_timer(&mut self) {
        self.armed_timer = None;
        self.deadline_timer = None;
        self.held_timer = None;
        self.scheduled_cache = None;
        self.channel_timer = None;
        self.suppressed_monitor_wait = false;
    }
    /// `#armLimitWait`: arms the next re-check of a limit wait, never sooner than the provider backoff. A limit
    /// that outlasts `GOAL_LIMIT_WAIT_WAKE_LIMIT` re-checks parks the goal, still active, until input; `false`
    /// then.
    fn arm_limit_wait(&mut self, delay_ms: f64, now: f64) -> bool {
        self.limit_wakes = self.limit_wakes.saturating_add(1);
        if self.limit_wakes > crate::provider_retry::GOAL_LIMIT_WAIT_WAKE_LIMIT {
            self.limit_wait_parked = self.goal.as_ref().map(|goal| goal.id.clone());
            self.provider_retry_delay_ms = None;
            return false;
        }
        let delay_ms = delay_ms
            .max(crate::provider_retry::limit_wait_floor_ms(self.provider_retry_attempts) as f64);
        self.provider_retry_delay_ms = Some(delay_ms);
        self.arm_timer(GoalWaitKind::ProviderRetry, delay_ms, delay_ms, false, now);
        true
    }
    /// `#parkUntilLadderReset` (senpi#3709): park on the soonest reset the run named; with no known reset,
    /// re-check on the provider backoff (15 s doubling to 30 min) rather than wait for input (senpi#4085).
    fn park_until_ladder_reset(&mut self, resume_at: Option<i64>, now: f64) {
        if !self
            .goal
            .as_ref()
            .is_some_and(|goal| goal.status == crate::types::GoalStatus::Active)
        {
            return;
        }
        self.cancel_timer();
        self.provider_retry_attempts = self.provider_retry_attempts.saturating_add(1);
        let delay_ms = resume_at.map_or(0, |resume_at| {
            crate::provider_retry::exhausted_ladder_resume_delay_ms(resume_at, now as i64)
        });
        self.arm_limit_wait(delay_ms as f64, now);
    }
    /// The goal a limit that never cleared just parked until input, once: the caller announces it.
    pub fn take_limit_wait_parked(&mut self) -> Option<String> {
        self.limit_wait_parked.take()
    }
    /// Consumes the wait for whichever arm fired: the primary timer, or the independent deadline retry when the
    /// primary callback was lost (senpi#4050). Whichever arm delivers clears both, so the wait is delivered once.
    pub fn take_current_continuation(
        &mut self,
        expected: ArmedTimer,
        now: f64,
        idle: bool,
        pending_messages: bool,
    ) -> Option<DueGoalContinuation> {
        if self.armed_timer != Some(expected) && self.deadline_timer != Some(expected) {
            return None;
        }
        // This callback can race the end of a turn. Do not consume its only recovery state on a decline: the
        // independent deadline retries once, and the reconcile after settlement retries as soon as the run is
        // idle (senpi#4050).
        if !idle || pending_messages {
            return None;
        }
        self.take_due_continuation(now, idle, pending_messages)
    }
    pub fn take_due_continuation(
        &mut self,
        now: f64,
        idle: bool,
        pending_messages: bool,
    ) -> Option<DueGoalContinuation> {
        let timer = self.armed_timer?;
        if now < timer.due_at_ms {
            return None;
        }
        self.armed_timer = None;
        // The wait is taken: neither arm may deliver it again (senpi#4050).
        self.deadline_timer = None;
        self.channel_timer = None;
        let schedule = self.scheduled_cache.take();
        let goal = self.goal.as_ref()?;
        if goal.status != crate::types::GoalStatus::Active || !idle || pending_messages {
            return None;
        }
        self.suppressed_monitor_wait = false;
        // A wait the lanes mode paused stays parked instead of delivering while a child lane is live
        // (senpi d5c7a6d8b). A drain fire still delivers what the sources left behind.
        if timer.kind == GoalWaitKind::Monitor
            && !timer.drain_fire
            && self.policy_suppresses_monitor()
        {
            self.park_requested_monitor();
            return None;
        }
        // A wake source armed during the grace owns the resumption; park on it instead of re-prompting (#5160).
        if timer.kind == GoalWaitKind::UserGrace && self.has_active_wake_sources() {
            if self.policy_suppresses_monitor() {
                self.park_requested_monitor();
                return None;
            }
            self.arm_timer(GoalWaitKind::Monitor, 1_000., 1_000., true, now);
            return None;
        }
        if timer.kind == GoalWaitKind::Monitor
            && !self.has_active_wake_sources()
            && !timer.drain_fire
        {
            return None;
        }
        let waited_ms = schedule.as_ref().map_or(timer.total_ms, |schedule| {
            (now - (schedule.due_at_ms - schedule.delay_ms)).max(0.0)
        });
        // A wait that only a pending question keeps alive counts toward the ask-user wake limit (#5160). A drain
        // fire does not count; the fork has no production manual fire-now path (`rpc_wait_surface` is test-only).
        if timer.kind == GoalWaitKind::Monitor && !timer.drain_fire && self.only_ask_user_is_live()
        {
            self.ask_user_wait_wakes += 1;
        }
        let timed_look =
            timer.kind == GoalWaitKind::Monitor && !timer.drain_fire && !self.question_pending();
        let delay_ms = schedule
            .as_ref()
            .map_or(timer.total_ms, |schedule| schedule.delay_ms);
        Some(DueGoalContinuation {
            goal: goal.clone(),
            path: match timer.kind {
                GoalWaitKind::Monitor => crate::continuation::GoalContinuationPath::MonitorDelayed,
                GoalWaitKind::ProviderRetry => {
                    crate::continuation::GoalContinuationPath::ProviderRecovery
                }
                GoalWaitKind::UserGrace => crate::continuation::GoalContinuationPath::UserGrace,
            },
            delay_ms,
            schedule,
            waited_ms,
            drain_fire: timer.drain_fire,
            wait_look: timed_look,
            quiet: timed_look && self.quiet_wait_ms.is_some(),
        })
    }
    /// The early look at a channel that stalled, went silent or went away: it consumes the wait and
    /// hands the model what its channels have to say (senpi dbe3480ea). `None` when the look is not
    /// due, or the session is busy and the wait stays for the next event.
    pub fn take_channel_look(
        &mut self,
        expected: ArmedTimer,
        now: f64,
        idle: bool,
        pending_messages: bool,
    ) -> Option<DueGoalContinuation> {
        if self.channel_timer != Some(expected) {
            return None;
        }
        self.channel_timer = None;
        if !self.direct_input_holds.is_empty() {
            // The person is typing: look again once they had time to send it.
            self.watch_channels(now);
            return None;
        }
        if !idle || pending_messages {
            return None;
        }
        let goal = self.goal.as_ref()?.clone();
        if goal.status != crate::types::GoalStatus::Active {
            self.cancel_timer();
            return None;
        }
        self.armed_timer = None;
        self.deadline_timer = None;
        self.held_timer = None;
        self.suppressed_monitor_wait = false;
        let schedule = self.scheduled_cache.take();
        let delay_ms = schedule
            .as_ref()
            .map_or(expected.total_ms, |schedule| schedule.delay_ms);
        let waited_ms = schedule.as_ref().map_or(expected.total_ms, |schedule| {
            (now - (schedule.due_at_ms - schedule.delay_ms)).max(0.0)
        });
        Some(DueGoalContinuation {
            goal,
            path: crate::continuation::GoalContinuationPath::MonitorDelayed,
            schedule,
            waited_ms,
            drain_fire: false,
            wait_look: false,
            quiet: false,
            delay_ms,
        })
    }
    /// The sources of a restored wait never reported within the grace: they cannot be waited for any longer.
    pub fn expire_channel_reports(&mut self, expected: ArmedTimer, now: f64) -> bool {
        if self.report_timer != Some(expected) {
            return false;
        }
        self.report_timer = None;
        self.channels.give_up_on_unreported();
        self.follow_channels(now);
        true
    }
    /// A turn is running from here to `note_turn_ended`; it tells the model itself what its channels delivered.
    pub fn note_turn_started(&mut self) {
        self.turn_running = true;
        self.channel_timer = None;
        self.channels.explain_losses();
    }
    pub fn note_turn_ended(&mut self) {
        self.turn_running = false;
    }
    /// The clean end of a turn: the channels it heard about, the losses it explains, and the quiet wait step
    /// (senpi dbe3480ea).
    pub fn note_channels_after_turn(
        &mut self,
        messages: &[maho_agent::types::AgentMessage],
        other_progress: bool,
        new_call: bool,
        new_effect: bool,
        checked_after_ms: Option<f64>,
    ) {
        self.channels.note_told(
            crate::channel_state_subscriptions::TERMINAL_MONITORS_WAKE_SOURCE,
            &crate::continuation::paused_monitors_told_in(messages),
        );
        let lost_during_turn = self.channels.has_loss();
        self.channels.explain_losses();
        if other_progress
            || new_call
            || lost_during_turn
            || (checked_after_ms.is_none() && new_effect)
        {
            // The far re-check armed during the quiet wait would hide a goal that stopped early after this work.
            if self.quiet_wait_ms.is_some()
                && self
                    .armed_timer
                    .is_some_and(|timer| timer.kind == GoalWaitKind::Monitor)
            {
                self.cancel_timer();
            }
            self.quiet_wait_ms = None;
        } else if let Some(checked) = checked_after_ms {
            self.quiet_wait_ms = Some(crate::cache_warm::next_goal_wait_delay_ms(checked));
        }
    }
    pub fn sync_goal(&mut self, goal: Option<&crate::types::Goal>) {
        if goal.map(|goal| goal.id.as_str()) != self.goal.as_ref().map(|goal| goal.id.as_str()) {
            self.reset_continuation_state();
        }
        // Only a resume (`/goal resume`, an accepted message) clears a stop, so the resumed goal starts a fresh
        // idle count and a fresh question wake count (senpi#5160).
        if self
            .goal
            .as_ref()
            .is_some_and(|goal| goal.continuation_stopped_at.is_some())
            && goal.is_some_and(|goal| goal.continuation_stopped_at.is_none())
        {
            self.idle_reply_streak = 0;
            self.ask_user_wait_wakes = 0;
        }
        self.goal = goal.cloned();
        if !goal.is_some_and(|goal| goal.status == crate::types::GoalStatus::Active) {
            self.cancel_timer();
            self.report_timer = None;
            self.pending_system_recovery = None;
            self.pending_provider_recovery = None;
            self.reset_continuation_state();
        }
    }
    pub fn rearm_monitor_backstop(
        &mut self,
        goal: &crate::types::Goal,
        parked: Option<&crate::parked_wait::ParkedGoalTimer>,
        now: f64,
        backstop_seconds: Option<f64>,
        question_idle_ms: f64,
        cache: Option<crate::cache_warm::GoalCacheWarmMetrics>,
    ) -> Option<crate::cache_warm::GoalCacheWarmScheduleData> {
        if goal.status != crate::types::GoalStatus::Active {
            return None;
        }
        // The released wait keeps the settings of the wait that was parked (senpi dbe3480ea).
        self.goal = Some(goal.clone());
        self.configured_backstop = backstop_seconds;
        self.last_cache = cache.clone();
        // `/goal-wake lanes`: while a notifying child lane is live the periodic monitor turns are parked
        // instead of scheduled (senpi d5c7a6d8b).
        if self.policy_suppresses_monitor() {
            self.park_requested_monitor();
            self.watch_channels(now);
            return None;
        }
        let schedule = self.schedule_monitor_wait(
            goal,
            parked,
            now,
            backstop_seconds,
            question_idle_ms,
            cache,
        );
        self.watch_channels(now);
        schedule
    }
    /// The wait on a live wake source that is not a question: the configured period, or one that grows
    /// while it is quiet (senpi dbe3480ea).
    fn wake_source_wait_ms(&self, backstop_seconds: Option<f64>, best_effort: bool) -> f64 {
        let period_ms = crate::cache_warm::resolve_goal_monitor_continuation_delay_ms(
            crate::cache_warm::resolve_goal_backstop_seconds_for_cache(
                backstop_seconds,
                best_effort,
            ),
        );
        if backstop_seconds.is_none() && self.channels.all_watched() {
            period_ms.max(self.quiet_wait_ms.unwrap_or(0.0))
        } else {
            period_ms
        }
    }
    fn schedule_monitor_wait(
        &mut self,
        goal: &crate::types::Goal,
        parked: Option<&crate::parked_wait::ParkedGoalTimer>,
        now: f64,
        backstop_seconds: Option<f64>,
        question_idle_ms: f64,
        cache: Option<crate::cache_warm::GoalCacheWarmMetrics>,
    ) -> Option<crate::cache_warm::GoalCacheWarmScheduleData> {
        self.suppressed_monitor_wait = false;
        if goal.status != crate::types::GoalStatus::Active
            || !self.has_active_wake_sources()
            || self.armed_timer.is_some()
            || self.held_timer.is_some()
        {
            return None;
        }
        self.goal = Some(goal.clone());
        self.configured_backstop = backstop_seconds;
        self.last_cache = cache.clone();
        let best_effort = cache
            .as_ref()
            .is_some_and(|metrics| metrics.cache_lifetime.as_deref() == Some("best-effort"));
        let ask_user_wait_ms = self.ask_user_wait_ms(now, question_idle_ms);
        let delay = parked
            .map(|wait| wait.delay_ms)
            .or(ask_user_wait_ms)
            .unwrap_or_else(|| self.wake_source_wait_ms(backstop_seconds, best_effort));
        let (scheduled_at, remaining, cache) = if let Some(wait) = parked {
            self.cache_warm_iteration = wait.iteration;
            (
                wait.due_at_ms - delay,
                (wait.due_at_ms - now).max(0.0),
                wait.cache.clone(),
            )
        } else {
            self.cache_warm_iteration += 1.0;
            (now, delay, cache)
        };
        let mut schedule = crate::cache_warm::create_goal_cache_warm_schedule_data(
            goal.id.clone(),
            delay,
            scheduled_at,
            self.cache_warm_iteration,
            self.channels.total(),
            self.channels.snapshot(),
            cache,
        );
        let told = self.channels.told();
        if !told.is_empty() {
            schedule.told_notices = Some(told);
        }
        if self.quiet_wait_ms.is_some() && ask_user_wait_ms.is_none() {
            schedule.quiet = Some(true);
        }
        self.scheduled_cache = Some(schedule.clone());
        self.arm_timer(GoalWaitKind::Monitor, remaining, delay, false, now);
        Some(schedule)
    }
    /// Goes on with the wait the branch records as parked, after a reload or in a new host: same iteration,
    /// cache snapshot, step and due time, no second card and no model turn. Most sources report only after
    /// this extension started, so each of the wait's sources counts as live until it reports or
    /// GOAL_REPORT_GRACE_MS has passed (senpi dbe3480ea).
    pub fn restore_parked_wait(
        &mut self,
        goal: &crate::types::Goal,
        parked: &crate::parked_wait::ParkedGoalWait,
        now: f64,
        backstop_seconds: Option<f64>,
        question_idle_ms: f64,
    ) -> (bool, Option<crate::cache_warm::GoalCacheWarmScheduleData>) {
        if goal.status != crate::types::GoalStatus::Active || goal.continuation_stopped_at.is_some()
        {
            return (false, None);
        }
        self.channels
            .expect(&parked.wake_sources, &parked.told_notices);
        // No channel is live any more: the wait cannot resume on a timer. A loss the report before
        // restore recorded stays in `channels`, so the SessionStart continuation tells it at once.
        if self.channels.total() == 0.0 {
            self.cancel_wait();
            self.report_timer = None;
            return (false, None);
        }
        self.goal = Some(goal.clone());
        self.configured_backstop = backstop_seconds;
        let cache = parked.timer.as_ref().and_then(|timer| timer.cache.clone());
        self.last_cache = cache.clone();
        if let Some(timer) = parked.timer.as_ref().filter(|timer| timer.quiet) {
            self.quiet_wait_ms = Some(timer.delay_ms);
        }
        // The sources of a restored wait report after this extension starts, also when lanes parks the
        // wait: without this grace an unreported source would leave an active goal stuck forever.
        if self.channels.awaits_reports() {
            self.report_timer = Some(ArmedTimer {
                kind: GoalWaitKind::Monitor,
                due_at_ms: now + crate::cache_warm::GOAL_REPORT_GRACE_MS,
                total_ms: crate::cache_warm::GOAL_REPORT_GRACE_MS,
                drain_fire: false,
            });
        }
        if self.policy_suppresses_monitor() {
            self.park_requested_monitor();
            self.watch_channels(now);
            let restored = self.logical_monitor_wait() || self.report_timer.is_some();
            return (restored, None);
        }
        let schedule = self.schedule_monitor_wait(
            goal,
            parked.timer.as_ref(),
            now,
            backstop_seconds,
            question_idle_ms,
            cache,
        );
        self.watch_channels(now);
        let restored = self.armed_timer.is_some()
            || self.held_timer.is_some()
            || self.suppressed_monitor_wait
            || self.report_timer.is_some()
            || self.channel_timer.is_some();
        (restored, schedule)
    }
    /// The deadline retry is armed independently: losing the primary callback must not lose the wait (senpi#4050).
    pub fn deadline_continuation(&self) -> Option<GoalWaitKind> {
        self.deadline_timer.map(|timer| timer.kind)
    }
    pub fn scheduled_continuation(&self) -> Option<GoalWaitKind> {
        self.armed_timer.map(|timer| timer.kind).or_else(|| {
            self.suppressed_monitor_wait
                .then_some(GoalWaitKind::Monitor)
        })
    }
    pub fn goal_wake_mode(&self) -> GoalWakeMode {
        self.goal_wake_mode
    }
    /// The monitor schedule a wake-source report produced (a released policy park), for the delivery
    /// owner to publish, with whether its cache-warm card is appended.
    pub fn take_pending_schedule(
        &mut self,
    ) -> Option<(crate::cache_warm::GoalCacheWarmScheduleData, bool)> {
        self.pending_schedule.take()
    }
    pub fn goal_wake_state(&self) -> GoalWakeState {
        let goal_active = self
            .goal
            .as_ref()
            .is_some_and(|goal| goal.status == crate::types::GoalStatus::Active);
        GoalWakeState {
            mode: self.goal_wake_mode,
            goal_active,
            child_count: self.live_child_count(),
            wake_source_count: self.channels.total(),
            question_pending: self.question_pending(),
            scheduled: self.scheduled_continuation(),
            effective: self.policy_suppresses_monitor() && goal_active,
            parked: self.suppressed_monitor_wait,
        }
    }
    /// `/goal-wake` mode; restoring the default releases a monitor wait the lanes mode parked (senpi
    /// d5c7a6d8b). Answers whether the caller should re-arm that wait now.
    pub fn set_goal_wake_mode(&mut self, mode: GoalWakeMode, stop_held: bool) -> bool {
        if self.goal_wake_mode == mode {
            return false;
        }
        let was_lanes = self.goal_wake_mode == GoalWakeMode::Lanes;
        self.goal_wake_mode = mode;
        if self.policy_suppresses_monitor() {
            self.park_monitor_for_policy();
            return false;
        }
        let goal_active = self
            .goal
            .as_ref()
            .is_some_and(|goal| goal.status == crate::types::GoalStatus::Active);
        let has_live_sources = self.has_active_wake_sources();
        let parked_monitor_wait = self.logical_monitor_wait() && self.suppressed_monitor_wait;
        // Extension slash commands dispatch before input events, so a command does not cancel the
        // timer itself. A real user prompt's admission calls noteUserPrompt -> cancelTimer, which
        // clears the wait; default mode must not re-arm from live sources alone.
        if was_lanes && goal_active && has_live_sources && parked_monitor_wait && !stop_held {
            self.suppressed_monitor_wait = false;
            return true;
        }
        if self.suppressed_monitor_wait {
            self.cancel_timer();
        }
        false
    }
    /// A parked monitor wait belongs to the idle state it was parked in; a turn that ends in provider
    /// failure, retry, deadline stop or pending input must not leave it behind (senpi d5c7a6d8b).
    pub fn cancel_suppressed_monitor_wait(&mut self) {
        if self.suppressed_monitor_wait {
            self.cancel_timer();
        }
    }
    /// A lanes-mode monitor wait never fires while the user's Stop holds the goal (senpi d5c7a6d8b).
    pub fn cancel_lanes_monitor_under_stop(&mut self, kind: GoalWaitKind, stop_held: bool) -> bool {
        if !stop_held || kind != GoalWaitKind::Monitor || self.goal_wake_mode != GoalWakeMode::Lanes
        {
            return false;
        }
        self.cancel_timer();
        true
    }
    fn live_child_count(&self) -> f64 {
        self.channels.children()
    }
    fn question_pending(&self) -> bool {
        self.channels.count("ask-user") > 0.0
    }
    fn policy_suppresses_monitor(&self) -> bool {
        self.goal_wake_mode == GoalWakeMode::Lanes
            && self.live_child_count() > 0.0
            && !self.question_pending()
    }
    fn logical_monitor_wait(&self) -> bool {
        self.logical_wait_kind() == Some(GoalWaitKind::Monitor)
    }
    fn logical_wait_kind(&self) -> Option<GoalWaitKind> {
        self.armed_timer
            .map(|timer| timer.kind)
            .or_else(|| self.held_timer.map(|timer| timer.kind))
            .or_else(|| {
                self.suppressed_monitor_wait
                    .then_some(GoalWaitKind::Monitor)
            })
    }
    /// Parks a monitor wait this generation requested (senpi d5c7a6d8b).
    fn park_requested_monitor(&mut self) {
        if self
            .logical_wait_kind()
            .is_some_and(|kind| kind != GoalWaitKind::Monitor)
        {
            return;
        }
        self.armed_timer = None;
        self.deadline_timer = None;
        self.held_timer = None;
        self.scheduled_cache = None;
        self.suppressed_monitor_wait = true;
        // A lanes-mode park suppresses the loss-grace look; an untold notice is still looked at.
        if !self.channels.has_untold_notice() {
            self.channel_timer = None;
        }
    }
    /// A source snapshot may park an existing monitor wait, but never invent one during active execution.
    fn park_monitor_for_policy(&mut self) {
        if self.logical_monitor_wait() {
            self.park_requested_monitor();
        }
    }
    fn release_policy_park(&mut self, next_total: f64, now: f64, idle_timeout_ms: f64) {
        if !self.suppressed_monitor_wait {
            return;
        }
        // Leave the logical monitor parked: the all-zero branch below arms the guarded 1 s drain.
        if next_total == 0.0 {
            return;
        }
        self.suppressed_monitor_wait = false;
        let Some(goal) = self
            .goal
            .clone()
            .filter(|goal| goal.status == crate::types::GoalStatus::Active)
        else {
            self.cancel_timer();
            return;
        };
        let backstop_seconds = self.configured_backstop;
        let cache = self.last_cache.clone();
        if let Some(schedule) =
            self.schedule_monitor_wait(&goal, None, now, backstop_seconds, idle_timeout_ms, cache)
        {
            self.pending_schedule = Some((schedule, true));
        }
    }
    /// Arms the early look at a channel that stalled, has been silent for long, or went away. One that went
    /// away gets time to deliver: a turn that starts meanwhile, or a queue that takes its place, calls the
    /// look off (senpi dbe3480ea).
    fn watch_channels(&mut self, now: f64) {
        if self.turn_running || !self.logical_monitor_wait() {
            self.channel_timer = None;
            return;
        }
        let grace_ms = if self.channels.has_untold_notice() {
            1_000.0
        } else if self.channels.has_loss() && !self.policy_suppresses_monitor() {
            crate::cache_warm::GOAL_LOSS_GRACE_MS
        } else {
            self.channel_timer = None;
            return;
        };
        let due_at_ms = now + grace_ms;
        if self
            .channel_timer
            .is_some_and(|timer| timer.due_at_ms <= due_at_ms)
        {
            return;
        }
        self.channel_timer = Some(ArmedTimer {
            kind: GoalWaitKind::Monitor,
            due_at_ms,
            total_ms: grace_ms,
            drain_fire: false,
        });
    }
    /// The channels changed while the goal waits: an ended wait fires, a doubtful channel is looked at soon.
    fn follow_channels(&mut self, now: f64) {
        if self.channels.total() == 0.0 && self.logical_monitor_wait() && !self.channels.has_loss()
        {
            self.suppressed_monitor_wait = false;
            self.arm_timer(GoalWaitKind::Monitor, 1000.0, 1000.0, true, now);
        } else {
            self.watch_channels(now);
        }
    }
    /// Marks that the next turn answers an admitted monitor-delayed continuation (senpi#5160).
    pub fn note_monitor_wake_admitted(&mut self) {
        self.awaiting_monitor_wake_reply = true;
    }
    /// A wake-source drain resets the idle count and clears the waiting-for-a-wake flag (senpi#5160).
    pub fn note_wake_drain(&mut self) {
        self.idle_reply_streak = 0;
        self.awaiting_monitor_wake_reply = false;
    }
    pub fn has_staged_recovery(&self) -> bool {
        self.pending_system_recovery.is_some() || self.pending_provider_recovery.is_some()
    }
    pub fn live_wake_sources(&self) -> Vec<String> {
        self.channels.live()
    }
    pub fn has_active_wake_sources(&self) -> bool {
        self.channels.total() > 0.0
    }
    /// The wake-source counts of the current wait, sorted by source.
    pub fn wake_source_snapshot(&self) -> BTreeMap<String, f64> {
        self.channels.snapshot()
    }
    pub fn told_notices(&self) -> Vec<String> {
        self.channels.told()
    }
    pub fn take_answering_wait_check_ms(&mut self) -> Option<f64> {
        self.answering_wait_check_ms.take()
    }
    pub fn hold_direct_input(&mut self, input_id: &str, now: f64) {
        if !self.direct_input_holds.insert(input_id.into()) || self.direct_input_holds.len() != 1 {
            return;
        }
        if let Some(timer) = self.armed_timer.take() {
            // The held wait is re-armed with both arms once the input is decided (senpi#4050).
            self.deadline_timer = None;
            self.held_timer = Some(HeldTimer {
                kind: timer.kind,
                remaining_ms: (timer.due_at_ms - now).max(0.0),
                held_at_ms: now,
                total_ms: timer.total_ms,
                drain_fire: timer.drain_fire,
            });
        }
    }
    pub fn resolve_direct_input(&mut self, input_id: &str, accepted: bool, now: f64) {
        if !self.direct_input_holds.remove(input_id) {
            return;
        }
        if accepted {
            self.held_timer = None;
            self.note_user_prompt();
            return;
        }
        if !self.direct_input_holds.is_empty() {
            return;
        }
        if let Some(held) = self.held_timer.take() {
            let remaining = (held.remaining_ms - (now - held.held_at_ms).max(0.0)).max(0.0);
            self.arm_timer(held.kind, remaining, held.total_ms, held.drain_fire, now);
        }
    }
    pub fn arm_timer(
        &mut self,
        kind: GoalWaitKind,
        remaining_ms: f64,
        total_ms: f64,
        drain_fire: bool,
        now: f64,
    ) {
        if !self.direct_input_holds.is_empty() {
            self.held_timer = Some(HeldTimer {
                kind,
                remaining_ms,
                held_at_ms: now,
                total_ms,
                drain_fire,
            });
            self.armed_timer = None;
            self.deadline_timer = None;
        } else {
            self.armed_timer = Some(ArmedTimer {
                kind,
                due_at_ms: now + remaining_ms,
                total_ms,
                drain_fire,
            });
            // Independently armed deadline retry: losing the primary callback must not lose the wait.
            self.deadline_timer = Some(ArmedTimer {
                kind,
                due_at_ms: now + remaining_ms + 1_000.,
                total_ms,
                drain_fire,
            });
        }
    }
    pub fn note_user_prompt(&mut self) {
        self.cancel_timer();
        self.ended_turn_was_user_initiated = true;
        self.reset_continuation_state();
    }
    pub fn note_continuation_started(&mut self) {
        self.ended_turn_was_user_initiated = false;
    }
    /// senpi#4050: a clean turn end discards an obsolete non-monitor wait so the next monitor
    /// wait can be scheduled instead of being declined behind it.
    pub fn discard_obsolete_non_monitor_wait(&mut self) {
        let armed_obsolete = self
            .armed_timer
            .is_some_and(|timer| timer.kind != GoalWaitKind::Monitor);
        let held_obsolete = self
            .held_timer
            .is_some_and(|timer| timer.kind != GoalWaitKind::Monitor);
        if armed_obsolete {
            self.armed_timer = None;
        }
        if held_obsolete {
            self.held_timer = None;
        }
        if (armed_obsolete || held_obsolete)
            && self.armed_timer.is_none()
            && self.held_timer.is_none()
        {
            self.scheduled_cache = None;
        }
    }
    /// senpi `resumeProviderRetryAfterRestart` (senpi#7449): a restart reopened a goal whose newest run ended on a
    /// provider error, so re-arm that run's retry wait instead of asking the provider again during start.
    pub fn resume_provider_retry_after_restart(
        &mut self,
        goal: crate::types::Goal,
        failure: &crate::session_start_continuation::TrailingProviderFailure,
        session_id: &str,
        now: f64,
    ) {
        self.armed_timer = None;
        self.deadline_timer = None;
        self.held_timer = None;
        self.goal = Some(goal);
        self.provider_retry_attempts = failure.attempts;
        let messages = [maho_agent::types::AgentMessage::Llm(
            maho_ai::types::Message::Assistant(std::sync::Arc::new(failure.failure.clone())),
        )];
        let delay_ms = crate::provider_retry::restart_provider_retry_delay_ms(
            &messages,
            failure.attempts,
            session_id,
            now as i64,
        ) as f64;
        self.provider_retry_delay_ms = Some(delay_ms);
        self.arm_timer(GoalWaitKind::ProviderRetry, delay_ms, delay_ms, false, now);
    }

    /// `afterAgentEnd`: a turn that did not end in a provider failure resets the backoff, so a
    /// later outage starts over at an immediate first retry.
    pub fn reset_provider_retry_backoff(&mut self) {
        self.provider_retry_attempts = 0;
        self.provider_retry_delay_ms = None;
        self.limit_wakes = 0;
    }
    /// A tool-using turn is forward progress, so it clears the repetition window instead of extending it.
    /// "Still waiting" is the right answer to every re-check of a wait, so a reply to a monitor wake holds
    /// the window (senpi dbe3480ea).
    pub fn record_assistant_output(
        &mut self,
        text: &str,
        turn_used_tools: bool,
        answered_monitor_wake: bool,
    ) {
        if turn_used_tools {
            self.recent_normalized_output_hashes.clear();
            return;
        }
        if answered_monitor_wake {
            return;
        }
        if crate::continuation::normalize_assistant_text(text).is_empty() {
            return;
        }
        self.recent_normalized_output_hashes
            .push(crate::continuation::hash_assistant_text(text));
        if self.recent_normalized_output_hashes.len() > 3 {
            self.recent_normalized_output_hashes.remove(0);
        }
    }
    pub fn reset_length_recovery_after_clean_stop(
        &mut self,
        goal: Option<&crate::types::Goal>,
        messages: &[maho_agent::types::AgentMessage],
    ) {
        if let Some(goal) = goal
            && crate::last_assistant_message::last_assistant_message(messages)
                .is_some_and(|message| message.stop_reason == maho_ai::types::StopReason::Stop)
        {
            self.consecutive_length_recoveries.remove(&goal.id);
        }
    }
    /// A turn the provider refused (a blocked pool, an outage) was not the model choosing to skip tools: it neither
    /// counts toward nor clears the stall streak (senpi#3975).
    pub fn record_settled_continuation_turn(
        &mut self,
        goal_id: &str,
        messages: &[maho_agent::types::AgentMessage],
        turn_used_tools: bool,
    ) {
        if crate::last_assistant_message::last_assistant_message(messages)
            .is_some_and(|message| message.stop_reason == maho_ai::types::StopReason::Error)
        {
            return;
        }
        self.record_toolless_continuation_turn(goal_id, turn_used_tools);
    }
    pub fn record_toolless_continuation_turn(&mut self, goal_id: &str, turn_used_tools: bool) {
        if self.toolless_streak_goal_id.as_deref() != Some(goal_id) {
            self.toolless_streak_goal_id = Some(goal_id.into());
            self.toolless_continuation_streak = 0;
        }
        if self.ended_turn_was_user_initiated {
            return;
        }
        if turn_used_tools {
            self.toolless_continuation_streak = 0;
        } else {
            self.toolless_continuation_streak += 1;
        }
    }
    /// senpi `cancelWait`: retire the armed/held wait and its schedule without touching recovery staging. The
    /// independent deadline retry goes with it, so a cancelled wait can never be delivered by the second arm (senpi#4050).
    pub fn cancel_wait(&mut self) {
        self.armed_timer = None;
        self.deadline_timer = None;
        self.held_timer = None;
        self.scheduled_cache = None;
        self.channel_timer = None;
        self.suppressed_monitor_wait = false;
    }
    pub fn reset_continuation_state(&mut self) {
        self.pending_system_recovery = None;
        self.pending_provider_recovery = None;
        self.provider_retry_attempts = 0;
        self.provider_retry_delay_ms = None;
        self.limit_wakes = 0;
        self.limit_wait_parked = None;
        self.cache_warm_iteration = 0.0;
        self.consecutive_length_recoveries.clear();
        self.recent_normalized_output_hashes.clear();
        self.recent_tool_effects.clear();
        self.recent_tool_calls.clear();
        self.last_turn_progress = (false, false);
        self.last_turn_new_tool_effect = false;
        self.toolless_continuation_streak = 0;
        self.idle_reply_streak = 0;
        self.ask_user_wait_wakes = 0;
        self.awaiting_monitor_wake_reply = false;
        self.answering_wait_check_ms = None;
        self.quiet_wait_ms = None;
        self.suppressed_monitor_wait = false;
        self.toolless_streak_goal_id = None;
    }
    /// `#recordToolEffect`: a tool turn is progress only when its calls and outcomes differ from
    /// every recent tool turn. With no history (first turn, or after a reload or input reset) there
    /// is nothing to prove change against, so it only seeds.
    pub fn record_tool_effect(
        &mut self,
        messages: &[maho_agent::types::AgentMessage],
    ) -> ToolEffectRecord {
        let Some(fingerprint) = crate::continuation::tool_effect_fingerprint(messages) else {
            return ToolEffectRecord {
                progress: false,
                new_effect: false,
                new_call: false,
            };
        };
        // Reading the same thing again is not work, whatever it answers.
        let calls = crate::continuation::tool_call_signatures(messages);
        let new_call = calls.iter().any(|call| {
            !self
                .recent_tool_calls
                .iter()
                .any(|turn| turn.contains(call))
        });
        self.recent_tool_calls.push_back(calls);
        while self.recent_tool_calls.len() > crate::continuation::GOAL_TOOL_EFFECT_WINDOW {
            self.recent_tool_calls.pop_front();
        }
        let seen = self.recent_tool_effects.contains(&fingerprint);
        let seeding = self.recent_tool_effects.is_empty();
        self.recent_tool_effects.push(fingerprint);
        if self.recent_tool_effects.len() > crate::continuation::GOAL_TOOL_EFFECT_WINDOW {
            self.recent_tool_effects.remove(0);
        }
        ToolEffectRecord {
            progress: !seen && !seeding,
            new_effect: !seen,
            new_call,
        }
    }
    /// Counts unattended replies that made no progress (#5160): a tool-less reply adds one; a new tool effect
    /// (the first one included), human input or todo progress resets; a tool turn repeating a recent effect or
    /// a truncated reply holds the count. Monitor-wake replies are paced by their backstop, not counted.
    pub fn record_idle_reply(
        &mut self,
        messages: &[maho_agent::types::AgentMessage],
        turn_used_tools: bool,
        progressed: bool,
        answered_monitor_wake: bool,
    ) {
        if self.ended_turn_was_user_initiated || progressed {
            self.idle_reply_streak = 0;
            return;
        }
        if answered_monitor_wake || turn_used_tools {
            return;
        }
        if crate::last_assistant_message::last_assistant_message(messages)
            .is_some_and(|message| message.stop_reason == maho_ai::types::StopReason::Length)
        {
            return;
        }
        self.idle_reply_streak += 1;
    }
    /// Unattended replies in a row that made no progress, the count the idle guard reads (#5160).
    pub fn idle_reply_streak(&self) -> u64 {
        self.idle_reply_streak
    }
    /// Timer wakes in a row that fired only because a question to the user was still pending, the count the
    /// awaiting-input guard reads (#5160).
    pub fn ask_user_wait_wakes(&self) -> u64 {
        self.ask_user_wait_wakes
    }
    /// Work done between wakes, a settled question, an accepted message or a resume means the goal is no
    /// longer only waiting on the question (#5160).
    pub fn reset_ask_user_wait_wakes(&mut self) {
        self.ask_user_wait_wakes = 0;
    }
    /// True when the pending ask-user question is the only live wake source.
    fn only_ask_user_is_live(&self) -> bool {
        let ask_user = self.channels.count("ask-user");
        ask_user > 0.0 && ask_user == self.channels.total()
    }
    pub fn ask_user_wait_ms(&self, now: f64, idle_timeout_ms: f64) -> Option<f64> {
        if self.channels.count("ask-user") <= 0.0 {
            return None;
        }
        let remaining = self.ask_user_deadline_at_ms.unwrap_or(0.0) - now;
        Some(
            crate::cache_warm::resolve_goal_monitor_continuation_delay_ms(Some(
                if remaining > 0.0 {
                    remaining / 1000.0
                } else {
                    idle_timeout_ms / 1000.0
                },
            )),
        )
    }
    pub fn note_ask_user_wait(
        &mut self,
        count: f64,
        deadlines: &[f64],
        now: f64,
        idle_timeout_ms: f64,
    ) {
        if count <= 0.0 {
            self.ask_user_deadline_at_ms = None;
            self.ask_user_wait_wakes = 0;
            return;
        }
        if let Some(deadline) = deadlines.iter().copied().reduce(f64::min) {
            self.ask_user_deadline_at_ms = Some(deadline);
            return;
        }
        if count > self.channels.count("ask-user") || self.ask_user_deadline_at_ms.is_none() {
            self.ask_user_deadline_at_ms = Some(now + idle_timeout_ms);
        }
    }
    pub fn set_wake_source_count(
        &mut self,
        source: &str,
        count: f64,
        deadlines: &[f64],
        now: f64,
        idle_timeout_ms: f64,
    ) -> WakeSourceChange {
        let event = serde_json::json!({
            "source": source,
            "activeCount": count,
            "items": deadlines
                .iter()
                .map(|deadline| serde_json::json!({"deadlineAtMs": deadline}))
                .collect::<Vec<_>>(),
        });
        self.set_wake_source_report(source, count, Some(&event), now, idle_timeout_ms)
    }
    /// A producer snapshot: a child source is a notifying lane; anything else is background work
    /// (senpi d5c7a6d8b). Stalled and silent channels come with it (senpi dbe3480ea).
    pub fn set_wake_source_report(
        &mut self,
        source: &str,
        count: f64,
        event: Option<&serde_json::Value>,
        now: f64,
        idle_timeout_ms: f64,
    ) -> WakeSourceChange {
        let deadlines = event
            .and_then(|data| data.get("items"))
            .and_then(serde_json::Value::as_array)
            .map_or_else(Vec::new, |items| {
                items
                    .iter()
                    .filter_map(|item| item.get("deadlineAtMs").and_then(serde_json::Value::as_f64))
                    .collect::<Vec<_>>()
            });
        self.apply_wake_source_report(source, count, &deadlines, event, now, idle_timeout_ms)
    }
    fn apply_wake_source_report(
        &mut self,
        source: &str,
        count: f64,
        deadlines: &[f64],
        event: Option<&serde_json::Value>,
        now: f64,
        idle_timeout_ms: f64,
    ) -> WakeSourceChange {
        let previous = self.channels.total();
        let deadline = self.ask_user_deadline_at_ms;
        let was_suppressed = self.policy_suppresses_monitor();
        if source == "ask-user" {
            self.note_ask_user_wait(count, deadlines, now, idle_timeout_ms);
        }
        self.channels.report(source, count, event);
        if !self.channels.awaits_reports() {
            self.report_timer = None;
        }
        let next_total = self.channels.total();
        let now_suppressed = self.policy_suppresses_monitor();
        if now_suppressed {
            self.park_monitor_for_policy();
        } else if was_suppressed || self.suppressed_monitor_wait {
            self.release_policy_park(next_total, now, idle_timeout_ms);
        }
        if previous > 0.0 && next_total == 0.0 {
            let kind = self.logical_wait_kind();
            if kind == Some(GoalWaitKind::Monitor) {
                self.suppressed_monitor_wait = false;
                self.arm_timer(GoalWaitKind::Monitor, 1000.0, 1000.0, true, now);
            } else {
                self.cache_warm_iteration = 0.0;
            }
            self.toolless_continuation_streak = 0;
            self.toolless_streak_goal_id = None;
            self.channel_timer = None;
            return WakeSourceChange::Drained;
        }
        self.watch_channels(now);
        if deadline != self.ask_user_deadline_at_ms {
            WakeSourceChange::QuestionDeadlineChanged
        } else {
            WakeSourceChange::CountsChanged
        }
    }
    pub fn dispose(&mut self) {
        *self = Self::default();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clean_stop_resets_only_the_matching_goal_length_recovery() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let mut monitor = MonitorAwareGoalContinuation {
            consecutive_length_recoveries: BTreeMap::from([("g".into(), 2), ("other".into(), 1)]),
            ..Default::default()
        };
        let message = maho_agent::types::AgentMessage::Llm(maho_ai::types::Message::Assistant(
            std::sync::Arc::new(maho_ai::providers::faux::faux_assistant_message(
                "done",
                Default::default(),
            )),
        ));
        monitor.reset_length_recovery_after_clean_stop(None, std::slice::from_ref(&message));
        assert_eq!(monitor.consecutive_length_recoveries["g"], 2);
        monitor.reset_length_recovery_after_clean_stop(Some(&goal), &[]);
        assert_eq!(monitor.consecutive_length_recoveries["g"], 2);
        monitor.reset_length_recovery_after_clean_stop(Some(&goal), &[message]);
        assert!(!monitor.consecutive_length_recoveries.contains_key("g"));
        assert_eq!(monitor.consecutive_length_recoveries["other"], 1);
    }
    #[test]
    fn stall_content_emits_machine_event_and_wraps_selected_prompt() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let api = maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = seen.clone();
        let _subscription = api.events.on(
            GOAL_MONITOR_STALL_EVENT,
            std::sync::Arc::new(move |data| captured.lock().unwrap().push(data.clone())),
        );
        let mut monitor = MonitorAwareGoalContinuation {
            toolless_continuation_streak: 3,
            ..Default::default()
        };
        let verdict = crate::monitor_continuation_types::ContinuingGoalContinuationVerdict {
            prompt: crate::continuation::ContinuationPrompt::Minimal,
            stall_notice: false,
        };
        assert_eq!(
            monitor.build_continuation_content(
                &api,
                &crate::test_context::context(),
                &goal,
                verdict,
                false
            ),
            crate::prompt::build_truncation_recovery_prompt()
        );
        assert!(seen.lock().unwrap().is_empty());
        let content = monitor.build_continuation_content(
            &api,
            &crate::test_context::context(),
            &goal,
            crate::monitor_continuation_types::ContinuingGoalContinuationVerdict {
                stall_notice: true,
                ..verdict
            },
            false,
        );
        assert!(content.starts_with("<goal_stall_check>"));
        assert!(content.ends_with(&crate::prompt::build_truncation_recovery_prompt()));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![serde_json::json!({"goalId":"g","consecutiveContinuations":3,"toolless":true})]
        );
    }
    #[test]
    fn source_drain_without_monitor_wait_resets_cache_iteration() {
        let mut monitor = MonitorAwareGoalContinuation {
            cache_warm_iteration: 4.0,
            ..Default::default()
        };
        monitor.set_wake_source_count("task", 1.0, &[], 0.0, 1000.0);
        assert_eq!(
            monitor.set_wake_source_count("task", 0.0, &[], 0.0, 1000.0),
            WakeSourceChange::Drained
        );
        assert_eq!(monitor.cache_warm_iteration, 0.0);
    }
    #[test]
    fn provider_recovery_is_staged_until_settlement_and_consumed_once() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let context = crate::test_context::context();
        for (will_retry, source, expected) in [
            (true, None, false),
            (false, Some(maho_ext_api::AbortSource::User), false),
            (false, None, true),
        ] {
            let event = maho_core::agent_abort_provenance::AgentEndEvent {
                messages: Vec::new(),
                will_retry,
                aborted: true,
                abort_source: source,
            };
            let mut monitor = MonitorAwareGoalContinuation::default();
            monitor.after_provider_failure(&context, Some(&goal), &event);
            let recovery = monitor.after_agent_settled(0.0, None);
            assert_eq!(recovery.is_some(), expected);
            if let Some((path, pending)) = recovery {
                assert_eq!(
                    path,
                    crate::continuation::GoalContinuationPath::ProviderRecovery
                );
                assert_eq!(pending.goal, goal);
                assert_eq!(pending.event, event);
            }
            assert!(monitor.after_agent_settled(0.0, None).is_none());
        }
    }
    #[test]
    fn provider_failure_backs_off_into_an_armed_retry_wake() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let context = crate::test_context::context();
        let event = maho_core::agent_abort_provenance::AgentEndEvent {
            messages: Vec::new(),
            will_retry: false,
            aborted: false,
            abort_source: None,
        };
        let mut monitor = MonitorAwareGoalContinuation::default();
        // The first consecutive recovery is immediate.
        monitor.after_provider_failure(&context, Some(&goal), &event);
        assert_eq!(
            monitor.after_agent_settled(0.0, None).unwrap().0,
            crate::continuation::GoalContinuationPath::ProviderRecovery
        );
        // The second one arms a delayed wake instead of sealing the turn.
        monitor.after_provider_failure(&context, Some(&goal), &event);
        assert!(monitor.after_agent_settled(0.0, None).is_none());
        assert_eq!(
            monitor.scheduled_continuation(),
            Some(GoalWaitKind::ProviderRetry)
        );
        assert_eq!(
            monitor.armed_timer.unwrap().due_at_ms,
            crate::provider_retry::PROVIDER_RETRY_BASE_MS as f64
        );
        assert!(monitor.take_due_continuation(1000.0, true, false).is_none());
        let due = monitor
            .take_due_continuation(15_000.0, true, false)
            .unwrap();
        assert_eq!(
            due.path,
            crate::continuation::GoalContinuationPath::ProviderRecovery
        );
        assert_eq!(due.goal.id, "g");
        assert_eq!(due.waited_ms, 15_000.0);
        // A wake without live monitor channels still fires: the provider is the wake source.
        assert!(!monitor.has_active_wake_sources());
        // The third consecutive recovery doubles the backoff.
        monitor.after_provider_failure(&context, Some(&goal), &event);
        assert!(monitor.after_agent_settled(15_000.0, None).is_none());
        assert_eq!(monitor.armed_timer.unwrap().due_at_ms, 45_000.0);
        // A turn that did not end in a provider failure starts the backoff over.
        monitor.reset_provider_retry_backoff();
        monitor.after_provider_failure(&context, Some(&goal), &event);
        assert!(monitor.after_agent_settled(45_000.0, None).is_some());
    }
    #[test]
    fn system_settlement_takes_precedence_and_consumes_both_staged_routes() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let event = maho_core::agent_abort_provenance::AgentEndEvent {
            messages: Vec::new(),
            will_retry: false,
            aborted: true,
            abort_source: Some(maho_ext_api::AbortSource::System),
        };
        let pending = PendingGoalRecovery {
            context: crate::test_context::context(),
            goal,
            event,
        };
        let mut monitor = MonitorAwareGoalContinuation {
            pending_system_recovery: Some(pending.clone()),
            pending_provider_recovery: Some(pending),
            ..Default::default()
        };
        assert_eq!(
            monitor.after_agent_settled(0.0, None).unwrap().0,
            crate::continuation::GoalContinuationPath::SystemRecovery
        );
        assert!(monitor.after_agent_settled(0.0, None).is_none());
    }
    #[test]
    fn system_recovery_requires_error_and_reset_discards_staged_recovery() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let context = crate::test_context::context();
        let mut assistant =
            maho_ai::providers::faux::faux_assistant_message("", Default::default());
        assistant.stop_reason = maho_ai::types::StopReason::Error;
        assistant.usage.cache_read = 120;
        assistant.usage.cache_write = 30;
        let event = maho_core::agent_abort_provenance::AgentEndEvent {
            messages: vec![maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::Assistant(std::sync::Arc::new(assistant)),
            )],
            will_retry: false,
            aborted: true,
            abort_source: Some(maho_ext_api::AbortSource::System),
        };
        let mut monitor = MonitorAwareGoalContinuation::default();
        assert!(
            monitor
                .after_system_abort(&context, Some(&goal), &event, 0.0, Some(270.0), 1000.0)
                .is_none()
        );
        assert_eq!(
            monitor.after_agent_settled(0.0, None).unwrap().0,
            crate::continuation::GoalContinuationPath::SystemRecovery
        );
        monitor.after_provider_failure(&context, Some(&goal), &event);
        monitor.reset_continuation_state();
        assert!(monitor.after_agent_settled(0.0, None).is_none());
        monitor.set_wake_source_count("task", 1.0, &[], 0.0, 1000.0);
        let schedule = monitor
            .after_system_abort(&context, Some(&goal), &event, 0.0, Some(270.0), 1000.0)
            .unwrap();
        assert_eq!(schedule.cache.unwrap().cached_tokens, 150.0);
        assert!(monitor.after_agent_settled(0.0, None).is_none());
    }
    #[test]
    fn restored_schedule_publishes_event_without_duplicate_card() {
        use maho_ext_api::*;
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), SourceInfo::default()),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            ExtensionRuntime::default(),
        );
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = seen.clone();
        let _subscription = api.events.on(
            GOAL_CONTINUATION_SCHEDULED_EVENT,
            std::sync::Arc::new(move |data| captured.lock().unwrap().push(data.clone())),
        );
        let schedule = crate::cache_warm::create_goal_cache_warm_schedule_data(
            "g".into(),
            1000.0,
            0.0,
            4.0,
            1.0,
            BTreeMap::from([("task".into(), 1.0)]),
            None,
        );
        publish_monitor_schedule(&api, &schedule, false).unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            vec![serde_json::to_value(schedule).unwrap()]
        );
    }
    #[test]
    fn due_backstop_is_single_use_and_requires_idle_live_source_unless_draining() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.arm_timer(GoalWaitKind::Monitor, 1000.0, 1000.0, false, 0.0);
        assert!(monitor.take_due_continuation(999.0, true, false).is_none());
        assert!(monitor.armed_timer.is_some());
        assert!(monitor.take_due_continuation(1000.0, true, false).is_none());
        assert!(monitor.armed_timer.is_none());
        monitor.arm_timer(GoalWaitKind::Monitor, 1000.0, 1000.0, true, 0.0);
        let due = monitor.take_due_continuation(1000.0, true, false).unwrap();
        assert!(due.drain_fire);
        assert_eq!(
            due.path,
            crate::continuation::GoalContinuationPath::MonitorDelayed
        );
        assert!(monitor.take_due_continuation(1000.0, true, false).is_none());
        monitor.arm_timer(GoalWaitKind::UserGrace, 1000.0, 1000.0, false, 0.0);
        assert!(
            monitor
                .take_due_continuation(1000.0, false, false)
                .is_none()
        );
    }
    /// senpi d634b9b2fc (#5160): the user grace keeps the grace even with a live wake source and parks on
    /// that source only when it fires; without a live source the grace delivers on its own path.
    #[test]
    fn a_due_user_grace_parks_on_a_live_wake_source_instead_of_prompting() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.arm_timer(GoalWaitKind::UserGrace, 10_000.0, 10_000.0, false, 0.0);
        monitor.set_wake_source_count(
            "terminal-background-sessions",
            1.0,
            &[],
            1_000.0,
            1_800_000.0,
        );
        assert!(
            monitor
                .take_due_continuation(10_000.0, true, false)
                .is_none()
        );
        assert_eq!(
            monitor.scheduled_continuation(),
            Some(GoalWaitKind::Monitor)
        );
        // Without a live source the grace delivers on its own path.
        let mut idle = MonitorAwareGoalContinuation::default();
        idle.sync_goal(Some(&goal));
        idle.arm_timer(GoalWaitKind::UserGrace, 10_000.0, 10_000.0, false, 0.0);
        let due = idle.take_due_continuation(10_000.0, true, false).unwrap();
        assert_eq!(
            due.path,
            crate::continuation::GoalContinuationPath::UserGrace
        );
    }
    #[test]
    fn restored_backstop_preserves_iteration_cache_and_original_due_time() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let parked = crate::parked_wait::ParkedGoalTimer {
            iteration: 4.0,
            delay_ms: 270_000.0,
            due_at_ms: 300_000.0,
            cache: Some(crate::cache_warm::GoalCacheWarmMetrics {
                ttl_seconds: Some(300.0),
                cache_lifetime: None,
                cached_tokens: 1000.0,
                estimated_saved_usd: None,
            }),
            quiet: false,
        };
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.set_wake_source_count("senpi-task", 1.0, &[], 0.0, 30_000.0);
        let schedule = monitor
            .rearm_monitor_backstop(&goal, Some(&parked), 200_000.0, Some(270.0), 30_000.0, None)
            .unwrap();
        assert_eq!(schedule.iteration, 4.0);
        assert_eq!(schedule.due_at_ms, 300_000.0);
        assert_eq!(schedule.cache, parked.cache);
        assert_eq!(monitor.armed_timer.unwrap().due_at_ms, 300_000.0);
        assert!(
            monitor
                .rearm_monitor_backstop(&goal, None, 200_000.0, Some(270.0), 30_000.0, None)
                .is_none()
        );
    }
    #[test]
    fn stopped_goal_cancels_wait_and_changed_identity_resets_repetition() {
        let mut goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.record_assistant_output("same", false, false);
        monitor.sync_goal(Some(&goal));
        assert_eq!(monitor.recent_normalized_output_hashes.len(), 1);
        goal.id = "next".into();
        monitor.sync_goal(Some(&goal));
        assert!(monitor.recent_normalized_output_hashes.is_empty());
        monitor.arm_timer(GoalWaitKind::Monitor, 1000.0, 1000.0, false, 0.0);
        goal.status = crate::types::GoalStatus::Blocked;
        monitor.sync_goal(Some(&goal));
        assert!(monitor.armed_timer.is_none());
    }
    #[test]
    fn deadline_arm_recovers_a_lost_primary_without_double_delivery() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.set_wake_source_count("task", 1.0, &[], 0.0, 1000.0);
        monitor.arm_timer(GoalWaitKind::Monitor, 1000.0, 1000.0, false, 0.0);
        let deadline = monitor.deadline_timer.unwrap();
        assert_eq!(deadline.due_at_ms, 2000.0);
        // A busy session declines the wake without consuming the wait's only recovery state.
        assert!(
            monitor
                .take_current_continuation(deadline, 2000.0, false, false)
                .is_none()
        );
        assert!(monitor.armed_timer.is_some() && monitor.deadline_timer.is_some());
        // The independent deadline arm delivers the wait its lost primary never got to.
        let due = monitor
            .take_current_continuation(deadline, 2000.0, true, false)
            .unwrap();
        assert_eq!(
            due.path,
            crate::continuation::GoalContinuationPath::MonitorDelayed
        );
        assert!(monitor.armed_timer.is_none() && monitor.deadline_timer.is_none());
        // The already-taken wait can never be delivered a second time.
        assert!(
            monitor
                .take_current_continuation(deadline, 2000.0, true, false)
                .is_none()
        );
    }
    #[test]
    fn overlapping_rejected_inputs_preserve_original_deadline() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.arm_timer(GoalWaitKind::Monitor, 1000.0, 1000.0, false, 0.0);
        monitor.hold_direct_input("a", 100.0);
        monitor.hold_direct_input("b", 200.0);
        monitor.resolve_direct_input("a", false, 300.0);
        assert!(monitor.armed_timer.is_none());
        monitor.resolve_direct_input("b", false, 400.0);
        assert_eq!(monitor.armed_timer.unwrap().due_at_ms, 1000.0);
    }
    #[test]
    fn accepted_input_cancels_held_wait() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.arm_timer(GoalWaitKind::Monitor, 1000.0, 1000.0, false, 0.0);
        monitor.scheduled_cache = Some(crate::cache_warm::create_goal_cache_warm_schedule_data(
            "g".into(),
            1000.0,
            0.0,
            1.0,
            0.0,
            BTreeMap::new(),
            None,
        ));
        monitor.hold_direct_input("a", 100.0);
        monitor.resolve_direct_input("a", true, 200.0);
        assert!(monitor.held_timer.is_none() && monitor.armed_timer.is_none());
        assert!(monitor.scheduled_cache.is_none());
        assert!(monitor.ended_turn_was_user_initiated);
    }
    #[test]
    fn earliest_question_deadline_overrides_count_heuristic() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.set_wake_source_count("ask-user", 2.0, &[9000.0, 5000.0], 1000.0, 30_000.0);
        assert_eq!(monitor.ask_user_wait_ms(2000.0, 30_000.0), Some(3000.0));
    }
    #[test]
    fn expired_question_deadline_uses_another_idle_window() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.set_wake_source_count("ask-user", 1.0, &[1000.0], 0.0, 30_000.0);
        assert_eq!(monitor.ask_user_wait_ms(2000.0, 30_000.0), Some(30_000.0));
    }
    /// senpi a451f43b48 (#5160): only a timer wake whose sole live wake source is a pending ask-user question
    /// counts toward the wake limit; a drain fire and a second live source do not count, and a settled
    /// question, an accepted message and a resume reset the count.
    #[test]
    fn only_timer_wakes_on_a_lone_pending_question_count_and_settling_resets() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.set_wake_source_count("ask-user", 1.0, &[], 0.0, 30_000.0);
        for expected in 1..=3 {
            monitor.arm_timer(GoalWaitKind::Monitor, 0.0, 0.0, false, 0.0);
            assert!(monitor.take_due_continuation(0.0, true, false).is_some());
            assert_eq!(monitor.ask_user_wait_wakes(), expected);
        }
        // A drain fire does not count.
        monitor.arm_timer(GoalWaitKind::Monitor, 0.0, 0.0, true, 0.0);
        assert!(monitor.take_due_continuation(0.0, true, false).is_some());
        assert_eq!(monitor.ask_user_wait_wakes(), 3);
        // A second live wake source means the wait is not only the question.
        monitor.set_wake_source_count("task", 1.0, &[], 0.0, 30_000.0);
        monitor.arm_timer(GoalWaitKind::Monitor, 0.0, 0.0, false, 0.0);
        assert!(monitor.take_due_continuation(0.0, true, false).is_some());
        assert_eq!(monitor.ask_user_wait_wakes(), 3);
        // The question settling resets the count.
        monitor.set_wake_source_count("ask-user", 0.0, &[], 0.0, 30_000.0);
        assert_eq!(monitor.ask_user_wait_wakes(), 0);
        // An accepted message resets the count.
        monitor.set_wake_source_count("task", 0.0, &[], 0.0, 30_000.0);
        monitor.set_wake_source_count("ask-user", 1.0, &[], 0.0, 30_000.0);
        monitor.arm_timer(GoalWaitKind::Monitor, 0.0, 0.0, false, 0.0);
        assert!(monitor.take_due_continuation(0.0, true, false).is_some());
        assert_eq!(monitor.ask_user_wait_wakes(), 1);
        monitor.note_user_prompt();
        assert_eq!(monitor.ask_user_wait_wakes(), 0);
        // A resume that clears the stop starts a fresh count.
        monitor.set_wake_source_count("ask-user", 1.0, &[], 0.0, 30_000.0);
        monitor.arm_timer(GoalWaitKind::Monitor, 0.0, 0.0, false, 0.0);
        assert!(monitor.take_due_continuation(0.0, true, false).is_some());
        assert_eq!(monitor.ask_user_wait_wakes(), 1);
        let stopped = crate::types::Goal {
            continuation_stopped_at: Some(1),
            ..goal.clone()
        };
        monitor.sync_goal(Some(&stopped));
        assert_eq!(monitor.ask_user_wait_wakes(), 1);
        monitor.sync_goal(Some(&goal));
        assert_eq!(monitor.ask_user_wait_wakes(), 0);
    }
    #[test]
    fn final_channel_drain_arms_one_second_resume() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.set_wake_source_count("task", 1.0, &[], 0.0, 30_000.0);
        monitor.arm_timer(GoalWaitKind::Monitor, 30_000.0, 30_000.0, false, 0.0);
        assert_eq!(
            monitor.set_wake_source_count("task", 0.0, &[], 500.0, 30_000.0),
            WakeSourceChange::Drained
        );
        assert_eq!(
            monitor.armed_timer.unwrap(),
            ArmedTimer {
                kind: GoalWaitKind::Monitor,
                due_at_ms: 1500.0,
                total_ms: 1000.0,
                drain_fire: true
            }
        );
    }
    #[test]
    fn channel_drain_during_admission_waits_for_rejection() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.set_wake_source_count("task", 1.0, &[], 0.0, 30_000.0);
        monitor.arm_timer(GoalWaitKind::Monitor, 30_000.0, 30_000.0, false, 0.0);
        monitor.hold_direct_input("input", 100.0);
        monitor.set_wake_source_count("task", 0.0, &[], 500.0, 30_000.0);
        assert!(monitor.armed_timer.is_none());
        monitor.resolve_direct_input("input", false, 700.0);
        assert_eq!(monitor.armed_timer.unwrap().due_at_ms, 1500.0);
    }
    #[test]
    fn tool_progress_clears_repetition_window() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.record_assistant_output("same", false, false);
        monitor.record_assistant_output("same", false, false);
        monitor.record_assistant_output("same", true, false);
        assert!(monitor.recent_normalized_output_hashes.is_empty());
    }
    #[test]
    fn output_history_retains_only_three_nonempty_turns() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        for text in ["a", "b", "c", "d", " "] {
            monitor.record_assistant_output(text, false, false);
        }
        assert_eq!(
            monitor.recent_normalized_output_hashes,
            ["b", "c", "d"].map(crate::continuation::hash_assistant_text)
        );
    }
    fn assistant_turn(
        stop_reason: maho_ai::types::StopReason,
    ) -> Vec<maho_agent::types::AgentMessage> {
        let mut assistant =
            maho_ai::providers::faux::faux_assistant_message("done", Default::default());
        assistant.stop_reason = stop_reason;
        vec![maho_agent::types::AgentMessage::Llm(
            maho_ai::types::Message::Assistant(std::sync::Arc::new(assistant)),
        )]
    }
    #[test]
    fn a_turn_the_provider_refused_never_counts_toward_the_toolless_streak() {
        let answered = assistant_turn(maho_ai::types::StopReason::Stop);
        let refused = assistant_turn(maho_ai::types::StopReason::Error);
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.record_settled_continuation_turn("g", &answered, false);
        assert_eq!(monitor.toolless_continuation_streak, 1);
        monitor.record_settled_continuation_turn("g", &refused, false);
        assert_eq!(monitor.toolless_continuation_streak, 1);
        monitor.record_settled_continuation_turn("g", &refused, true);
        assert_eq!(monitor.toolless_continuation_streak, 1);
        monitor.record_settled_continuation_turn("g", &answered, false);
        assert_eq!(monitor.toolless_continuation_streak, 2);
    }
    #[test]
    fn the_pause_notice_names_the_local_time_and_the_exact_instant() {
        let notice = provider_pause_notice(1_795_359_840_000);
        assert!(notice.starts_with("Goal paused until "), "{notice}");
        assert!(
            notice.contains(
                "(2026-11-22T15:04:00.000Z): the provider cannot serve before then. It resumes once at that time."
            ),
            "{notice}"
        );
    }
    #[test]
    fn a_provider_limit_with_a_stated_reset_parks_until_it_with_one_notice_naming_it() {
        let goal:crate::types::Goal=serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap();
        let ui = std::sync::Arc::new(crate::test_context::Ui::default());
        let mut context = crate::test_context::context();
        context.ui = ui.clone();
        let reset: i64 = 1_795_359_840_000;
        let mut limited = maho_ai::providers::faux::faux_assistant_message("", Default::default());
        limited.stop_reason = maho_ai::types::StopReason::Error;
        limited.provider_diagnostic = Some(maho_ai::types::ProviderDiagnostic {
            category: maho_ai::types::ProviderDiagnosticCategory::RateLimit,
            http_status: None,
            code: Some("credential_pool_blocked".into()),
            evidence: maho_ai::types::ProviderDiagnosticEvidence::StructuredCode,
            resets_at: Some(reset),
            account_pool: None,
        });
        let event = maho_core::agent_abort_provenance::AgentEndEvent {
            messages: vec![maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::Assistant(std::sync::Arc::new(limited)),
            )],
            will_retry: false,
            aborted: false,
            abort_source: None,
        };
        let now = (reset - 3_600_000) as f64;
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.after_provider_failure(&context, Some(&goal), &event);
        assert!(monitor.after_agent_settled(now, None).is_none());
        assert_eq!(
            monitor.scheduled_continuation(),
            Some(GoalWaitKind::ProviderRetry)
        );
        assert_eq!(
            monitor.armed_timer.unwrap().due_at_ms,
            reset as f64 + 1000.0
        );
        assert_eq!(
            *ui.notices.lock().unwrap(),
            vec![provider_pause_notice(reset)]
        );
        assert!(
            monitor
                .take_due_continuation(now + 1000.0, true, false)
                .is_none()
        );
        let due = monitor
            .take_due_continuation(reset as f64 + 1000.0, true, false)
            .unwrap();
        assert_eq!(
            due.path,
            crate::continuation::GoalContinuationPath::ProviderRecovery
        );
        assert_eq!(ui.notices.lock().unwrap().len(), 1);
    }
    #[test]
    fn user_turn_is_exempt_from_toolless_streak() {
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.note_user_prompt();
        monitor.record_toolless_continuation_turn("g", false);
        assert_eq!(monitor.toolless_continuation_streak, 0);
        monitor.note_continuation_started();
        monitor.record_toolless_continuation_turn("g", false);
        assert_eq!(monitor.toolless_continuation_streak, 1);
    }
    #[test]
    fn tool_effect_seeds_then_counts_only_new_effects() {
        let turn = |text: &str| {
            let result: maho_ai::types::ToolResultMessage = serde_json::from_value(
                serde_json::json!({"role":"toolResult","toolCallId":"c","toolName":"read","content":[{"type":"text","text":text}],"isError":false,"timestamp":0}),
            )
            .unwrap();
            vec![maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::ToolResult(result),
            )]
        };
        let mut monitor = MonitorAwareGoalContinuation::default();
        assert_eq!(
            monitor.record_tool_effect(&turn("a")),
            ToolEffectRecord {
                progress: false,
                new_effect: true,
                // The turn carries only a tool result: no call, so no new call.
                new_call: false,
            }
        );
        assert!(monitor.record_tool_effect(&turn("b")).progress);
        assert!(!monitor.record_tool_effect(&turn("a")).progress);
        monitor.reset_continuation_state();
        assert!(!monitor.record_tool_effect(&turn("c")).progress);
    }
    /// senpi 4b18d1b071 (#5160): replying to a monitor event holds the idle count, wake-source drain and
    /// resume reset it, and a grace timer armed before a wake source appeared re-parks on the monitor wait.
    #[test]
    fn idle_reply_count_holds_on_monitor_reply_resets_on_drain_and_resume_and_reparks_late_grace() {
        let goal: crate::types::Goal = serde_json::from_value(serde_json::json!({
            "id": "g", "threadId": "s", "objective": "work", "status": "active",
            "tokensUsed": 0, "timeUsedSeconds": 0, "createdAt": 0, "updatedAt": 0
        }))
        .unwrap();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        for _ in 0..7 {
            monitor.record_idle_reply(&[], false, false, false);
        }
        assert_eq!(monitor.idle_reply_streak(), 7);
        monitor.record_idle_reply(&[], false, false, true);
        assert_eq!(monitor.idle_reply_streak(), 7);
        monitor.record_idle_reply(&[], false, false, false);
        assert_eq!(monitor.idle_reply_streak(), 8);
        monitor.note_wake_drain();
        assert_eq!(monitor.idle_reply_streak(), 0);

        monitor.record_idle_reply(&[], false, false, false);
        assert_eq!(monitor.idle_reply_streak(), 1);
        let stopped = crate::types::Goal {
            continuation_stopped_at: Some(1),
            ..goal.clone()
        };
        monitor.sync_goal(Some(&stopped));
        assert_eq!(monitor.idle_reply_streak(), 1);
        monitor.sync_goal(Some(&goal));
        assert_eq!(monitor.idle_reply_streak(), 0);

        monitor.set_wake_source_count("terminal-background-sessions", 1.0, &[], 0.0, 30_000.0);
        monitor.arm_timer(GoalWaitKind::UserGrace, 10_000.0, 10_000.0, false, 0.0);
        assert!(
            monitor
                .take_due_continuation(10_000.0, true, false)
                .is_none()
        );
        assert_eq!(
            monitor.scheduled_continuation(),
            Some(GoalWaitKind::Monitor)
        );
    }

    fn active_goal() -> crate::types::Goal {
        serde_json::from_value(serde_json::json!({"id":"g","threadId":"s","objective":"work","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":0,"updatedAt":0})).unwrap()
    }
    // senpi#3709: a run whose fallback ladder ran out waits for the reset it named, past the 6 h wake cap.
    #[test]
    fn a_spent_ladder_parks_the_goal_on_its_reset() {
        let reset: i64 = 7 * 3_600_000;
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&active_goal()));
        let exhausted = Some(maho_ext_api::FallbackExhausted {
            resume_at: Some(reset),
        });
        assert!(monitor.after_agent_settled(0.0, exhausted).is_none());
        let timer = monitor.armed_timer.unwrap();
        assert_eq!(timer.kind, GoalWaitKind::ProviderRetry);
        assert_eq!(timer.due_at_ms, (reset + 1_000) as f64);
    }
    // senpi#4085: a limit that outlasts its re-checks parks the goal, still active, until input.
    #[test]
    fn a_limit_that_outlasts_its_rechecks_parks_the_goal_until_input() {
        let limit = crate::provider_retry::GOAL_LIMIT_WAIT_WAKE_LIMIT;
        let exhausted = Some(maho_ext_api::FallbackExhausted { resume_at: None });
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&active_goal()));
        for wake in 1..=limit {
            assert!(monitor.after_agent_settled(0.0, exhausted).is_none());
            assert!(monitor.armed_timer.is_some(), "re-check {wake} is armed");
            assert_eq!(monitor.take_limit_wait_parked(), None);
        }
        assert!(monitor.after_agent_settled(0.0, exhausted).is_none());
        assert!(monitor.armed_timer.is_none());
        assert_eq!(monitor.provider_retry_delay_ms, None);
        assert_eq!(monitor.take_limit_wait_parked().as_deref(), Some("g"));
        monitor.reset_provider_retry_backoff();
        assert!(monitor.after_agent_settled(0.0, exhausted).is_none());
        assert!(monitor.armed_timer.is_some());
    }
    // senpi#4085: a refusal for a limit that names no reset waits the backoff floor instead of recovering at once.
    #[test]
    fn a_limit_refusal_waits_the_backoff_floor_instead_of_recovering_at_once() {
        let mut limited = maho_ai::providers::faux::faux_assistant_message("", Default::default());
        limited.stop_reason = maho_ai::types::StopReason::Error;
        limited.provider_diagnostic = Some(maho_ai::types::ProviderDiagnostic {
            category: maho_ai::types::ProviderDiagnosticCategory::RateLimit,
            http_status: Some(429),
            code: None,
            evidence: maho_ai::types::ProviderDiagnosticEvidence::StructuredStatus,
            resets_at: None,
            account_pool: None,
        });
        let event = maho_core::agent_abort_provenance::AgentEndEvent {
            messages: vec![maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::Assistant(std::sync::Arc::new(limited)),
            )],
            will_retry: false,
            aborted: false,
            abort_source: None,
        };
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.after_provider_failure(
            &crate::test_context::context(),
            Some(&active_goal()),
            &event,
        );
        assert!(monitor.after_agent_settled(0.0, None).is_none());
        assert_eq!(
            monitor.armed_timer.unwrap().due_at_ms,
            crate::provider_retry::PROVIDER_RETRY_BASE_MS as f64
        );
    }
    // senpi d5c7a6d8b: /goal-wake lanes parks the periodic monitor while a notifying child lane is live.
    fn child_source_event() -> serde_json::Value {
        serde_json::json!({"source": "senpi-task", "activeCount": 1, "kind": "children"})
    }
    #[test]
    fn lanes_parks_the_monitor_while_a_notifying_child_is_live_and_drains_once_it_ends() {
        let goal = active_goal();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        assert!(!monitor.set_goal_wake_mode(GoalWakeMode::Lanes, false));
        monitor.set_wake_source_report(
            "senpi-task",
            1.0,
            Some(&child_source_event()),
            0.0,
            30_000.0,
        );
        assert!(
            monitor
                .rearm_monitor_backstop(&goal, None, 0.0, Some(270.0), 30_000.0, None)
                .is_none()
        );
        assert!(monitor.armed_timer.is_none());
        let state = monitor.goal_wake_state();
        assert!(state.effective && state.parked);
        assert_eq!(state.child_count, 1.0);
        assert_eq!(state.scheduled, Some(GoalWaitKind::Monitor));
        assert!(
            crate::goal_wake::format_goal_wake_status(&state)
                .contains("parked by /goal-wake lanes")
        );
        // The last child ends: the guarded one-second drain delivers once.
        assert_eq!(
            monitor.set_wake_source_report(
                "senpi-task",
                0.0,
                Some(&serde_json::json!({"source":"senpi-task","activeCount":0,"kind":"children"})),
                10_000.0,
                30_000.0,
            ),
            WakeSourceChange::Drained
        );
        let timer = monitor.armed_timer.unwrap();
        assert_eq!(
            (timer.kind, timer.drain_fire),
            (GoalWaitKind::Monitor, true)
        );
        assert!(
            monitor
                .take_due_continuation(10_999.0, true, false)
                .is_none()
        );
        let due = monitor
            .take_due_continuation(11_000.0, true, false)
            .unwrap();
        assert!(due.drain_fire);
        assert!(
            monitor
                .take_due_continuation(11_000.0, true, false)
                .is_none()
        );
    }
    #[test]
    fn lanes_keeps_the_backstop_without_a_child_lane_and_in_default_mode() {
        let goal = active_goal();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.set_wake_source_report(
            "terminal-monitors",
            1.0,
            Some(&serde_json::json!({"source":"terminal-monitors","activeCount":1})),
            0.0,
            30_000.0,
        );
        assert!(!monitor.set_goal_wake_mode(GoalWakeMode::Lanes, false));
        let schedule = monitor
            .rearm_monitor_backstop(&goal, None, 0.0, Some(270.0), 30_000.0, None)
            .unwrap();
        assert_eq!(schedule.delay_ms, 270_000.0);
        assert!(!monitor.goal_wake_state().parked);
        // A child source in default mode keeps today's 270 s backstop too.
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.set_wake_source_report(
            "senpi-task",
            1.0,
            Some(&child_source_event()),
            0.0,
            30_000.0,
        );
        assert!(
            monitor
                .rearm_monitor_backstop(&goal, None, 0.0, Some(270.0), 30_000.0, None)
                .is_some()
        );
        assert!(!monitor.goal_wake_state().effective);
    }
    #[test]
    fn a_pending_question_releases_the_lanes_park_on_its_own_deadline() {
        let goal = active_goal();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.set_goal_wake_mode(GoalWakeMode::Lanes, false);
        monitor.set_wake_source_report(
            "senpi-task",
            1.0,
            Some(&child_source_event()),
            0.0,
            1_800_000.0,
        );
        assert!(
            monitor
                .rearm_monitor_backstop(&goal, None, 0.0, Some(270.0), 1_800_000.0, None)
                .is_none()
        );
        assert!(monitor.suppressed_monitor_wait);
        // A question arrives while the child lane is still live: its deadline owns the wait again.
        let question = serde_json::json!({"source":"ask-user","activeCount":1,"items":[{"id":"q","deadlineAtMs":1_800_000}]});
        monitor.set_wake_source_report("ask-user", 1.0, Some(&question), 1_000.0, 1_800_000.0);
        let (schedule, append_card) = monitor.take_pending_schedule().expect("released wait");
        assert!(append_card);
        assert_eq!(schedule.delay_ms, 1_799_000.0);
        assert!(!monitor.suppressed_monitor_wait);
        assert_eq!(monitor.armed_timer.unwrap().due_at_ms, 1_800_000.0);
    }
    #[test]
    fn switching_back_to_default_releases_the_parked_monitor_wait() {
        let goal = active_goal();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.set_goal_wake_mode(GoalWakeMode::Lanes, false);
        monitor.set_wake_source_report(
            "senpi-task",
            1.0,
            Some(&child_source_event()),
            0.0,
            30_000.0,
        );
        monitor.rearm_monitor_backstop(&goal, None, 0.0, Some(270.0), 30_000.0, None);
        assert!(monitor.suppressed_monitor_wait);
        assert!(
            monitor.set_goal_wake_mode(GoalWakeMode::Default, false),
            "the caller re-arms the released wait"
        );
        assert!(!monitor.suppressed_monitor_wait);
        assert!(
            monitor.armed_timer.is_none(),
            "the delivery owner arms the released wait"
        );
        // A stopped goal never revives the parked wait.
        let mut stopped = MonitorAwareGoalContinuation::default();
        stopped.sync_goal(Some(&goal));
        stopped.set_goal_wake_mode(GoalWakeMode::Lanes, false);
        stopped.set_wake_source_report(
            "senpi-task",
            1.0,
            Some(&child_source_event()),
            0.0,
            30_000.0,
        );
        stopped.rearm_monitor_backstop(&goal, None, 0.0, Some(270.0), 30_000.0, None);
        assert!(!stopped.set_goal_wake_mode(GoalWakeMode::Default, true));
        assert!(!stopped.suppressed_monitor_wait);
    }
    #[test]
    fn a_fresh_source_snapshot_after_a_stop_does_not_revive_the_parked_wait() {
        let goal = active_goal();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.set_goal_wake_mode(GoalWakeMode::Lanes, false);
        monitor.set_wake_source_report(
            "senpi-task",
            1.0,
            Some(&child_source_event()),
            0.0,
            30_000.0,
        );
        monitor.rearm_monitor_backstop(&goal, None, 0.0, Some(270.0), 30_000.0, None);
        monitor.cancel_wait();
        monitor.set_wake_source_report(
            "senpi-task",
            1.0,
            Some(&child_source_event()),
            1_000.0,
            30_000.0,
        );
        let state = monitor.goal_wake_state();
        assert!(!state.parked);
        assert_eq!(state.scheduled, None);
    }
    #[test]
    fn a_due_user_grace_parks_on_a_live_child_in_lanes_mode_instead_of_arming_a_drain() {
        let goal = active_goal();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.set_goal_wake_mode(GoalWakeMode::Lanes, false);
        monitor.set_wake_source_report(
            "senpi-task",
            1.0,
            Some(&child_source_event()),
            0.0,
            30_000.0,
        );
        monitor.arm_timer(GoalWaitKind::UserGrace, 10_000.0, 10_000.0, false, 0.0);
        assert!(
            monitor
                .take_due_continuation(10_000.0, true, false)
                .is_none()
        );
        let state = monitor.goal_wake_state();
        assert!(state.parked);
        assert!(
            monitor.armed_timer.is_none(),
            "the parked wait is not a drain fire"
        );
        // When the child ends, the guarded drain still delivers once.
        assert_eq!(
            monitor.set_wake_source_report(
                "senpi-task",
                0.0,
                Some(&serde_json::json!({"source":"senpi-task","activeCount":0,"kind":"children"})),
                20_000.0,
                30_000.0,
            ),
            WakeSourceChange::Drained
        );
        assert!(monitor.armed_timer.is_some_and(|timer| timer.drain_fire));
        assert!(
            monitor
                .take_due_continuation(21_000.0, true, false)
                .is_some()
        );
    }
    #[test]
    fn a_lanes_monitor_wait_never_fires_while_stop_holds_the_goal() {
        let goal = active_goal();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.set_goal_wake_mode(GoalWakeMode::Lanes, false);
        monitor.set_wake_source_report(
            "terminal-monitors",
            1.0,
            Some(&serde_json::json!({"source":"terminal-monitors","activeCount":1})),
            0.0,
            30_000.0,
        );
        monitor.arm_timer(GoalWaitKind::Monitor, 1_000.0, 1_000.0, false, 0.0);
        assert!(!monitor.cancel_lanes_monitor_under_stop(GoalWaitKind::Monitor, false));
        assert!(monitor.armed_timer.is_some());
        assert!(monitor.cancel_lanes_monitor_under_stop(GoalWaitKind::Monitor, true));
        assert!(monitor.armed_timer.is_none());
        // A provider retry is never what this guard is about.
        let mut default = MonitorAwareGoalContinuation::default();
        default.sync_goal(Some(&goal));
        default.arm_timer(GoalWaitKind::ProviderRetry, 1_000.0, 1_000.0, false, 0.0);
        assert!(!default.cancel_lanes_monitor_under_stop(GoalWaitKind::ProviderRetry, true));
        assert!(default.armed_timer.is_some());
    }
    // senpi dbe3480ea: an unconfigured wait on watched channels grows after re-checks that changed nothing.
    fn watched_monitor_event() -> serde_json::Value {
        serde_json::json!({"source":"terminal-monitors","activeCount":1,"stalled":[]})
    }
    /// A successful tool turn of one call: `bash <command>` answering `output`.
    fn tool_turn(name: &str, command: &str, output: &str) -> Vec<maho_agent::types::AgentMessage> {
        let mut assistant = maho_ai::providers::faux::faux_assistant_message(
            vec![maho_ai::providers::faux::faux_tool_call(
                name,
                serde_json::Map::from_iter([("command".to_owned(), serde_json::json!(command))]),
                Some("c1"),
            )],
            Default::default(),
        );
        assistant.stop_reason = maho_ai::types::StopReason::ToolUse;
        let result: maho_ai::types::ToolResultMessage = serde_json::from_value(serde_json::json!({
            "role": "toolResult",
            "toolCallId": "c1",
            "toolName": name,
            "content": [{"type": "text", "text": output}],
            "isError": false,
            "timestamp": 0
        }))
        .unwrap();
        vec![
            maho_agent::types::AgentMessage::Llm(maho_ai::types::Message::Assistant(
                std::sync::Arc::new(assistant),
            )),
            maho_agent::types::AgentMessage::Llm(maho_ai::types::Message::ToolResult(result)),
        ]
    }
    #[test]
    fn a_quiet_wait_grows_after_rechecks_that_changed_nothing_and_restarts_after_work() {
        let goal = active_goal();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.set_wake_source_report(
            "terminal-monitors",
            1.0,
            Some(&watched_monitor_event()),
            0.0,
            30_000.0,
        );
        let first = monitor
            .rearm_monitor_backstop(&goal, None, 0.0, None, 30_000.0, None)
            .unwrap();
        assert_eq!(first.delay_ms, 270_000.0);
        assert_eq!(first.quiet, None);
        let due = monitor
            .take_due_continuation(270_000.0, true, false)
            .unwrap();
        assert!(
            due.wait_look,
            "a timer re-check with no question pending is a timed look"
        );
        assert!(!due.quiet);
        assert_eq!(due.delay_ms, 270_000.0);
        // Nothing changed in the look: the next wait is the next step, at least twice as long.
        monitor.note_channels_after_turn(&[], false, false, false, Some(due.delay_ms));
        assert_eq!(monitor.quiet_wait_ms, Some(3_600_000.0));
        let second = monitor
            .rearm_monitor_backstop(&goal, None, 270_000.0, None, 30_000.0, None)
            .unwrap();
        assert_eq!(second.delay_ms, 3_600_000.0);
        assert_eq!(second.quiet, Some(true));
        let due = monitor
            .take_due_continuation(270_000.0 + 3_600_000.0, true, false)
            .unwrap();
        assert!(due.quiet);
        monitor.note_channels_after_turn(&[], false, false, false, Some(due.delay_ms));
        assert_eq!(monitor.quiet_wait_ms, Some(7_200_000.0));
        // A new tool call in the look is work: the wait starts over with the early re-check.
        let messages = tool_turn("bash", "npm run build", "built");
        let effect = monitor.record_tool_effect(&messages);
        assert!(effect.new_call);
        monitor.note_channels_after_turn(
            &messages,
            false,
            effect.new_call,
            effect.new_effect,
            Some(3_600_000.0),
        );
        assert_eq!(monitor.quiet_wait_ms, None);
        let restarted = monitor
            .rearm_monitor_backstop(&goal, None, 4_000_000.0, None, 30_000.0, None)
            .unwrap();
        assert_eq!(restarted.delay_ms, 270_000.0);
    }
    #[test]
    fn a_configured_backstop_or_an_unwatched_channel_never_grows_the_wait() {
        let goal = active_goal();
        let mut configured = MonitorAwareGoalContinuation::default();
        configured.sync_goal(Some(&goal));
        configured.set_wake_source_report(
            "terminal-monitors",
            1.0,
            Some(&watched_monitor_event()),
            0.0,
            30_000.0,
        );
        configured.quiet_wait_ms = Some(3_600_000.0);
        let schedule = configured
            .rearm_monitor_backstop(&goal, None, 0.0, Some(270.0), 30_000.0, None)
            .unwrap();
        assert_eq!(
            schedule.delay_ms, 270_000.0,
            "a period the user set is kept"
        );
        let mut unwatched = MonitorAwareGoalContinuation::default();
        unwatched.sync_goal(Some(&goal));
        unwatched.set_wake_source_report(
            "custom",
            1.0,
            Some(&serde_json::json!({"source":"custom","activeCount":1})),
            0.0,
            30_000.0,
        );
        unwatched.quiet_wait_ms = Some(3_600_000.0);
        let schedule = unwatched
            .rearm_monitor_backstop(&goal, None, 0.0, None, 30_000.0, None)
            .unwrap();
        assert_eq!(
            schedule.delay_ms, 270_000.0,
            "only watched channels make silence mean nothing happened"
        );
    }
    #[test]
    fn a_repeated_call_is_not_new_work_and_a_monitor_wake_reply_holds_the_repetition_window() {
        let goal = active_goal();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        let first = monitor.record_tool_effect(&tool_turn("bash", "npm run build", "built"));
        assert!(first.new_call && first.new_effect);
        let same = monitor.record_tool_effect(&tool_turn("bash", "npm run build", "built"));
        assert!(!same.new_call, "reading the same thing again is not work");
        assert!(!same.new_effect);
        monitor.record_assistant_output("Still waiting.", false, false);
        assert_eq!(monitor.recent_normalized_output_hashes.len(), 1);
        monitor.record_assistant_output("Still waiting.", false, true);
        assert_eq!(
            monitor.recent_normalized_output_hashes.len(),
            1,
            "a reply to a monitor wake holds the repetition window"
        );
    }
    #[test]
    fn a_stalled_channel_arms_an_early_look_that_tells_the_model_its_notice() {
        use maho_ext_api::*;
        let goal = active_goal();
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.set_wake_source_report(
            "terminal-monitors",
            2.0,
            Some(&serde_json::json!({"source":"terminal-monitors","activeCount":2,"stalled":[{"id":"m1","description":"build","reason":"the monitor is paused and drops its output"}]})),
            0.0,
            30_000.0,
        );
        monitor
            .rearm_monitor_backstop(&goal, None, 0.0, None, 30_000.0, None)
            .unwrap();
        assert_eq!(
            monitor.channels.total(),
            1.0,
            "the stalled channel is not a live one"
        );
        let look = monitor
            .channel_timer
            .expect("an untold notice is looked at at once");
        assert_eq!(look.due_at_ms, 1_000.0);
        let due = monitor
            .take_channel_look(look, 1_000.0, true, false)
            .unwrap();
        assert!(!due.wait_look, "a channel look is not a timed look");
        let verdict = crate::monitor_continuation_types::ContinuingGoalContinuationVerdict {
            prompt: crate::continuation::ContinuationPrompt::Full,
            stall_notice: false,
        };
        let content = monitor.build_continuation_content(
            &api,
            &crate::test_context::context(),
            &goal,
            verdict,
            false,
        );
        assert!(content.starts_with("<goal_wait_notice>"), "{content}");
        assert!(content.contains(
            "m1 (build) can no longer deliver: the monitor is paused and drops its output."
        ));
        assert!(
            monitor
                .told_notices()
                .iter()
                .any(|key| key == "stalled:terminal-monitors:m1")
        );
    }
    #[test]
    fn a_timed_look_asks_for_one_line_and_skips_the_stall_row() {
        use maho_ext_api::*;
        let goal = active_goal();
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let ui = std::sync::Arc::new(crate::test_context::Ui::default());
        let mut context = crate::test_context::context();
        context.ui = ui.clone();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.toolless_continuation_streak = 5;
        let verdict = crate::monitor_continuation_types::ContinuingGoalContinuationVerdict {
            prompt: crate::continuation::ContinuationPrompt::Full,
            stall_notice: true,
        };
        let content = monitor.build_continuation_content(&api, &context, &goal, verdict, true);
        assert!(content.contains("<goal_wait_look>"), "{content}");
        assert!(content.contains("Still waiting: <what for>"));
        assert!(content.contains("<goal_stall_check>"));
        assert!(
            ui.notices.lock().unwrap().is_empty(),
            "a timed look adds no stall row of its own"
        );
    }
    #[test]
    fn restoring_a_parked_wait_keeps_its_step_and_due_time_until_the_sources_report() {
        let goal = active_goal();
        let parked = crate::parked_wait::ParkedGoalWait {
            timer: Some(crate::parked_wait::ParkedGoalTimer {
                iteration: 2.0,
                delay_ms: 14_400_000.0,
                due_at_ms: 14_600_000.0,
                cache: None,
                quiet: true,
            }),
            wake_sources: crate::wait_progress::ResumptionChannelCounts::from([(
                "terminal-monitors".to_owned(),
                1.0,
            )]),
            told_notices: Vec::new(),
        };
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        let (restored, schedule) =
            monitor.restore_parked_wait(&goal, &parked, 200_000.0, None, 30_000.0);
        assert!(restored);
        let schedule = schedule.expect("the restored wait is scheduled");
        assert_eq!(schedule.iteration, 2.0);
        assert_eq!(schedule.due_at_ms, 14_600_000.0);
        assert_eq!(schedule.quiet, Some(true));
        assert_eq!(monitor.armed_timer.unwrap().due_at_ms, 14_600_000.0);
        assert!(monitor.channels.awaits_reports());
        let report = monitor
            .report_timer
            .expect("the sources have time to report");
        assert_eq!(report.due_at_ms, 200_000.0 + 300_000.0);
        // A watched source reporting keeps the parked wait and its due time.
        monitor.set_wake_source_report(
            "terminal-monitors",
            1.0,
            Some(&watched_monitor_event()),
            210_000.0,
            30_000.0,
        );
        assert!(!monitor.channels.awaits_reports());
        assert_eq!(monitor.report_timer, None);
        assert_eq!(monitor.armed_timer.unwrap().due_at_ms, 14_600_000.0);
        assert_eq!(monitor.quiet_wait_ms, Some(14_400_000.0));
        let due = monitor
            .take_due_continuation(14_600_000.0, true, false)
            .unwrap();
        assert!(due.wait_look && due.quiet);
    }
    #[test]
    fn a_restored_source_that_never_reports_is_given_up_and_the_wait_drains() {
        let goal = active_goal();
        let parked = crate::parked_wait::ParkedGoalWait {
            timer: Some(crate::parked_wait::ParkedGoalTimer {
                iteration: 1.0,
                delay_ms: 270_000.0,
                due_at_ms: 270_000.0,
                cache: None,
                quiet: false,
            }),
            wake_sources: crate::wait_progress::ResumptionChannelCounts::from([(
                "senpi-task".to_owned(),
                1.0,
            )]),
            told_notices: Vec::new(),
        };
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        let (restored, _) = monitor.restore_parked_wait(&goal, &parked, 0.0, None, 30_000.0);
        assert!(restored);
        let report = monitor.report_timer.expect("report grace");
        assert!(monitor.expire_channel_reports(report, 300_000.0));
        let timer = monitor.armed_timer.unwrap();
        assert!(
            timer.drain_fire,
            "a source that never reported drains the wait"
        );
        let due = monitor
            .take_due_continuation(301_000.0, true, false)
            .unwrap();
        assert!(due.drain_fire);
    }
    #[test]
    fn a_stopped_goal_never_restores_its_parked_wait() {
        let mut goal = active_goal();
        goal.continuation_stopped_at = Some(1);
        let parked = crate::parked_wait::ParkedGoalWait {
            timer: None,
            wake_sources: crate::wait_progress::ResumptionChannelCounts::from([(
                "terminal-monitors".to_owned(),
                1.0,
            )]),
            told_notices: Vec::new(),
        };
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        let (restored, schedule) = monitor.restore_parked_wait(&goal, &parked, 0.0, None, 30_000.0);
        assert!(!restored && schedule.is_none());
    }
    #[test]
    fn lanes_restore_arms_the_report_grace_and_keeps_the_parked_backstop_settings() {
        let goal = active_goal();
        let cache = crate::cache_warm::GoalCacheWarmMetrics {
            ttl_seconds: None,
            cache_lifetime: Some("best-effort".into()),
            cached_tokens: 1_200.0,
            estimated_saved_usd: None,
        };
        let parked = crate::parked_wait::ParkedGoalWait {
            timer: Some(crate::parked_wait::ParkedGoalTimer {
                iteration: 2.0,
                delay_ms: 600_000.0,
                due_at_ms: 600_000.0,
                cache: Some(cache.clone()),
                quiet: false,
            }),
            wake_sources: crate::wait_progress::ResumptionChannelCounts::from([
                ("senpi-task".to_owned(), 1.0),
                ("terminal-monitors".to_owned(), 1.0),
            ]),
            told_notices: Vec::new(),
        };
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.set_goal_wake_mode(GoalWakeMode::Lanes, false);
        let (restored, schedule) =
            monitor.restore_parked_wait(&goal, &parked, 0.0, Some(10.0), 30_000.0);
        assert!(restored && schedule.is_none());
        assert!(monitor.armed_timer.is_none());
        assert!(monitor.suppressed_monitor_wait);
        let report = monitor
            .report_timer
            .expect("lanes restore still gives awaited sources their grace");
        assert_eq!(report.due_at_ms, crate::cache_warm::GOAL_REPORT_GRACE_MS);
        assert_eq!(monitor.configured_backstop, Some(10.0));
        assert_eq!(monitor.last_cache, Some(cache.clone()));
        // A child lane ends while another source stays live: the released park keeps the configured period.
        monitor.set_wake_source_report(
            "senpi-task",
            0.0,
            Some(&serde_json::json!({"source":"senpi-task","activeCount":0,"kind":"children"})),
            1_000.0,
            30_000.0,
        );
        let (schedule, append_card) = monitor
            .take_pending_schedule()
            .expect("the released park schedules its wait");
        assert!(append_card);
        assert_eq!(schedule.delay_ms, 10_000.0);
        assert_eq!(schedule.cache, Some(cache));
    }
    #[test]
    fn a_lanes_parked_rearm_keeps_configured_backstop_and_cache_for_release() {
        let goal = active_goal();
        let cache = crate::cache_warm::GoalCacheWarmMetrics {
            ttl_seconds: None,
            cache_lifetime: Some("best-effort".into()),
            cached_tokens: 900.0,
            estimated_saved_usd: None,
        };
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.set_goal_wake_mode(GoalWakeMode::Lanes, false);
        monitor.set_wake_source_report(
            "senpi-task",
            1.0,
            Some(&child_source_event()),
            0.0,
            30_000.0,
        );
        monitor.set_wake_source_report(
            "terminal-monitors",
            1.0,
            Some(&watched_monitor_event()),
            0.0,
            30_000.0,
        );
        assert!(
            monitor
                .rearm_monitor_backstop(&goal, None, 0.0, Some(10.0), 30_000.0, Some(cache.clone()))
                .is_none()
        );
        assert!(monitor.suppressed_monitor_wait);
        assert_eq!(monitor.configured_backstop, Some(10.0));
        assert_eq!(monitor.last_cache, Some(cache.clone()));
        monitor.set_wake_source_report(
            "senpi-task",
            0.0,
            Some(&serde_json::json!({"source":"senpi-task","activeCount":0,"kind":"children"})),
            1_000.0,
            30_000.0,
        );
        let (schedule, _) = monitor
            .take_pending_schedule()
            .expect("the released park schedules its wait");
        assert_eq!(schedule.delay_ms, 10_000.0);
        assert_eq!(schedule.cache, Some(cache));
    }
    #[test]
    fn restoring_a_parked_wait_after_its_sources_drained_keeps_the_loss_for_the_next_turn() {
        let goal = active_goal();
        let parked = crate::parked_wait::ParkedGoalWait {
            timer: Some(crate::parked_wait::ParkedGoalTimer {
                iteration: 1.0,
                delay_ms: 270_000.0,
                due_at_ms: 270_000.0,
                cache: None,
                quiet: false,
            }),
            wake_sources: crate::wait_progress::ResumptionChannelCounts::from([(
                "terminal-monitors".to_owned(),
                1.0,
            )]),
            told_notices: Vec::new(),
        };
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        // The source reported `0` before restore ran: the wait has no live channel left.
        monitor.set_wake_source_report(
            "terminal-monitors",
            0.0,
            Some(&serde_json::json!({"source":"terminal-monitors","activeCount":0})),
            0.0,
            30_000.0,
        );
        let (restored, schedule) =
            monitor.restore_parked_wait(&goal, &parked, 1_000.0, None, 30_000.0);
        assert!(!restored && schedule.is_none());
        assert!(
            monitor.armed_timer.is_none()
                && monitor.report_timer.is_none()
                && monitor.channel_timer.is_none()
        );
        assert_eq!(
            monitor.channels.take_notices(),
            ["terminal-monitors went from 1 to 0 live channels and delivered nothing."]
        );
    }
    fn many_call_turn(count: usize) -> Vec<maho_agent::types::AgentMessage> {
        let mut calls = Vec::new();
        for index in 0..count {
            let id = format!("c{index}");
            calls.push(maho_ai::providers::faux::faux_tool_call(
                "bash",
                serde_json::Map::from_iter([(
                    "command".to_owned(),
                    serde_json::json!(format!("echo {index}")),
                )]),
                Some(&id),
            ));
        }
        let mut assistant =
            maho_ai::providers::faux::faux_assistant_message(calls, Default::default());
        assistant.stop_reason = maho_ai::types::StopReason::ToolUse;
        let result: maho_ai::types::ToolResultMessage = serde_json::from_value(serde_json::json!({
            "role": "toolResult",
            "toolCallId": "c0",
            "toolName": "bash",
            "content": [{"type": "text", "text": "ok"}],
            "isError": false,
            "timestamp": 0
        }))
        .unwrap();
        vec![
            maho_agent::types::AgentMessage::Llm(maho_ai::types::Message::Assistant(
                std::sync::Arc::new(assistant),
            )),
            maho_agent::types::AgentMessage::Llm(maho_ai::types::Message::ToolResult(result)),
        ]
    }
    #[test]
    fn a_turn_with_more_calls_than_the_window_is_still_remembered_as_one_turn() {
        let goal = active_goal();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        let turn = many_call_turn(crate::continuation::GOAL_TOOL_EFFECT_WINDOW + 16);
        let first = monitor.record_tool_effect(&turn);
        assert!(first.new_call);
        let again = monitor.record_tool_effect(&turn);
        assert!(
            !again.new_call,
            "the same long turn repeated is not new work"
        );
    }
    #[test]
    fn parking_for_lanes_clears_a_loss_grace_look_and_scheduling_clears_the_park_flag() {
        let goal = active_goal();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.set_wake_source_report(
            "terminal-monitors",
            2.0,
            Some(&serde_json::json!({"source":"terminal-monitors","activeCount":2,"stalled":[]})),
            0.0,
            30_000.0,
        );
        monitor
            .rearm_monitor_backstop(&goal, None, 0.0, None, 30_000.0, None)
            .unwrap();
        monitor.set_wake_source_report(
            "terminal-monitors",
            1.0,
            Some(&serde_json::json!({"source":"terminal-monitors","activeCount":1,"stalled":[]})),
            1_000.0,
            30_000.0,
        );
        let loss_look = monitor
            .channel_timer
            .expect("a loss without a word is looked at after the grace");
        assert_eq!(
            loss_look.due_at_ms,
            1_000.0 + crate::cache_warm::GOAL_LOSS_GRACE_MS
        );
        monitor.set_goal_wake_mode(GoalWakeMode::Lanes, false);
        monitor.set_wake_source_report(
            "senpi-task",
            1.0,
            Some(&child_source_event()),
            2_000.0,
            30_000.0,
        );
        assert!(monitor.suppressed_monitor_wait);
        assert_eq!(
            monitor.channel_timer, None,
            "lanes parks the loss-grace look too"
        );
        monitor.suppressed_monitor_wait = true;
        let schedule = monitor.schedule_monitor_wait(&goal, None, 3_000.0, None, 30_000.0, None);
        assert!(schedule.is_some());
        assert!(!monitor.suppressed_monitor_wait);
    }
    #[test]
    fn a_timed_look_is_recorded_as_answered_only_after_its_prompt_is_queued() {
        let goal = active_goal();
        let mut monitor = MonitorAwareGoalContinuation::default();
        monitor.sync_goal(Some(&goal));
        monitor.set_wake_source_report(
            "terminal-monitors",
            1.0,
            Some(&watched_monitor_event()),
            0.0,
            30_000.0,
        );
        monitor
            .rearm_monitor_backstop(&goal, None, 0.0, None, 30_000.0, None)
            .unwrap();
        let due = monitor
            .take_due_continuation(270_000.0, true, false)
            .unwrap();
        assert!(due.wait_look);
        assert_eq!(monitor.answering_wait_check_ms, None);
        assert_eq!(monitor.take_answering_wait_check_ms(), None);
    }
}
