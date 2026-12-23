use crate::{
    monitor_continuation::MonitorAwareGoalContinuation,
    turn_end_liveness::*,
    types::{Goal, GoalStatus},
};
use maho_core::agent_abort_provenance::AgentEndEvent;
use maho_ext_api::{ExtensionApi, ExtensionContext, ExtensionFailure};
// PERF-DIVERGENCE(goal/turn-end-liveness-report.ts): upstream reads the branch once per check;
// this port scans the branch the agent_end handler already read.
pub fn deadline_stop_pending(branch: &[maho_ext_api::SessionEntry]) -> bool {
    for entry in branch.iter().rev() {
        if entry.kind == "message" && entry.data["message"]["role"] == "user" {
            return false;
        }
        if entry.kind == "custom" && entry.data["customType"] == "deadline-stop" {
            let data = &entry.data["data"];
            if matches!(data["kind"].as_str(), Some("inactivity" | "max_runtime"))
                && ["limitMs", "elapsedMs", "at"]
                    .iter()
                    .all(|key| data[*key].as_f64().is_some_and(f64::is_finite))
            {
                return true;
            }
        }
    }
    false
}
pub fn collect_turn_end_liveness_input(
    ctx: &ExtensionContext,
    end: (&AgentEndEvent, &[maho_ext_api::SessionEntry], Option<&str>),
    goal: Option<&Goal>,
    todo_outcome: Option<&str>,
    stop_and_pending: (bool, bool),
    monitor: &MonitorAwareGoalContinuation,
    now: i64,
) -> Result<TurnEndLivenessInput, ExtensionFailure> {
    // senpi reads the decision off `AgentEndEvent.continuation`; here it travels with the event (senpi#3900).
    let (event, branch, continuation) = end;
    let (deadline_stop, pending) = stop_and_pending;
    let count = crate::todo_gate::open_todo_task_contents(branch).len();
    let open_work = if let Some(goal) = goal.filter(|goal| goal.status == GoalStatus::Active) {
        OpenWork::ActiveGoal {
            goal_id: goal.id.clone(),
        }
    } else if count > 0 {
        OpenWork::OpenTodos { count }
    } else {
        OpenWork::None
    };
    let mut expectations = monitor
        .live_wake_sources()
        .into_iter()
        .map(|source| WakeExpectation::WakeSource { source })
        .collect::<Vec<_>>();
    if let Some(timer) = monitor.scheduled_continuation() {
        expectations.push(WakeExpectation::ArmedTimer {
            timer: match timer {
                crate::wait_progress::GoalWaitKind::Monitor => "monitor",
                crate::wait_progress::GoalWaitKind::ProviderRetry => "providerRetry",
                crate::wait_progress::GoalWaitKind::UserGrace => "userGrace",
            }
            .into(),
        });
    }
    if monitor.has_staged_recovery() {
        expectations.push(WakeExpectation::RecoveryStaged);
    }
    if matches!(continuation, None | Some("queued")) && ctx.has_pending_messages()? {
        expectations.push(if ctx.has_queued_person_input()? {
            WakeExpectation::UserInputQueued
        } else {
            WakeExpectation::PendingMessages
        });
    } else if continuation == Some("queued") {
        // The host already decided this end continues through a queued input; by the time the
        // report runs the queue can be drained already, so keep the expectation the queued
        // continuation stands for instead of reading as a settled end.
        expectations.push(WakeExpectation::PendingMessages);
    }
    if crate::todo_owed_backstop::called_ask_user(&event.messages)
        || crate::todo_owed_backstop::ends_with_question(
            &crate::lifecycle_helpers::last_assistant_text(&event.messages),
        )
    {
        expectations.push(WakeExpectation::QuestionToUser);
    }
    let pause_state = ctx.get_pause_state()?;
    let ledger_hold = pause_state["holds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|hold| hold["kind"].as_str())
        .next()
        .map(str::to_owned);
    // A decided continuation owns the retry flag: only a decided retry is one. The retry verdict reads this
    // flag; `ended_by` below names how the run ended and never depends on it (senpi 7ea000a670,
    // turn-end-liveness-report.ts `willRetry`).
    let will_retry = match continuation {
        None => event.will_retry,
        Some("retry") => true,
        Some(_) => false,
    };
    Ok(TurnEndLivenessInput {
        is_child_session: ctx.session_manager.is_child_session(),
        mode: ctx.mode,
        ended_by: match continuation {
            None => classify_turn_end(event),
            Some(_) => {
                // Upstream: `classifyTurnEnd(continuation === undefined ? event : { ...event, willRetry: false })`,
                // for a decided retry too: a retry flag would hide the provider error the run ended on.
                let mut classified = event.clone();
                classified.will_retry = false;
                classify_turn_end(&classified)
            }
        },
        ledger_hold,
        will_retry,
        deadline_stop,
        required_compaction: continuation == Some("required-compaction"),
        goal_stopped: goal
            .is_some_and(|goal| matches!(goal.status, GoalStatus::Paused | GoalStatus::Blocked)),
        open_work,
        continuation_queued: if pending {
            Some("goal".into())
        } else if todo_outcome == Some("delivered") {
            Some("todo-backstop".into())
        } else {
            None
        },
        expectations,
        budget_spent: goal.is_some_and(|goal| {
            goal.status == GoalStatus::Active && goal.continuation_stopped_at.is_some()
        }) || matches!(todo_outcome, Some("cap" | "capped")),
        provider_retry_at_ms: crate::provider_retry::provider_retry_at(&event.messages, now),
    })
}
pub fn report_turn_end_liveness(
    pi: &ExtensionApi,
    ctx: &ExtensionContext,
    input: &TurnEndLivenessInput,
    branch: &[maho_ext_api::SessionEntry],
) {
    let goal = crate::store::read_goal(&crate::store_ref::context_goal_store_ref(ctx))
        .unwrap_or_else(|error| {
            maho_ext_api::diagnostic(&format!("goal lifecycle read failed: {error}"));
            None
        });
    report_with_goal(pi, ctx, input, goal.as_ref(), Some(branch));
}

/// `branch` is the branch the caller already read, or `None` to read it only when the verdict is
/// stalled.
fn report_with_goal(
    pi: &ExtensionApi,
    ctx: &ExtensionContext,
    input: &TurnEndLivenessInput,
    goal: Option<&Goal>,
    branch: Option<&[maho_ext_api::SessionEntry]>,
) {
    let verdict = evaluate_turn_end_liveness(input);
    pi.events.emit(
        TURN_END_LIVENESS_EVENT,
        &serde_json::json!({"sessionId":ctx.session_manager.session_id(),"verdict":verdict,
            "goal":goal,
            "input":{"endedBy":input.ended_by,"willRetry":input.will_retry,"deadlineStop":input.deadline_stop,
            "goalStopped":input.goal_stopped,"openWork":input.open_work,"continuationQueued":input.continuation_queued,
            "expectations":effective_wakes(input),"budgetSpent":input.budget_spent,"providerRetryAtMs":input.provider_retry_at_ms}}),
    );
    if matches!(verdict, TurnEndLivenessVerdict::Stalled { .. })
        && !match branch {
            Some(branch) => repeats_last_stall(branch, &verdict),
            None => repeats_last_stall(&ctx.session_manager.get_branch(), &verdict),
        }
        && let Err(error) = pi.append_entry(
            TURN_END_LIVENESS_ENTRY_TYPE,
            Some(serde_json::json!({"verdict":verdict,"openWork":input.open_work})),
        )
    {
        maho_ext_api::diagnostic(&format!("goal_continuation_record_write_failed: {error}"));
    }
}

pub fn report_turn_end_liveness_facts(
    pi: &ExtensionApi,
    ctx: &ExtensionContext,
    facts: &crate::lifecycle_facts::GoalLifecycleFacts,
) -> Option<TurnEndLivenessVerdict> {
    if let Some(input) = &facts.input {
        report_with_goal(pi, ctx, input, facts.goal.as_ref(), None);
        Some(evaluate_turn_end_liveness(input))
    } else {
        None
    }
}

pub fn collect_and_report_restored_turn_end_liveness(
    pi: &ExtensionApi,
    ctx: &ExtensionContext,
    restored_end: &AgentEndEvent,
    goal: Option<Option<&Goal>>,
) -> Option<TurnEndLivenessVerdict> {
    let reference = crate::store_ref::context_goal_store_ref(ctx);
    let facts =
        crate::lifecycle_facts::collect_goal_lifecycle_facts(&reference, Some(restored_end), goal)?;
    report_turn_end_liveness_facts(pi, ctx, &facts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::providers::faux::faux_assistant_message;
    use maho_ext_api::LoadedExtension;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    struct TestCapture(Mutex<Vec<maho_ext_api::CustomMessage>>, Mutex<Vec<String>>);
    impl maho_ext_api::ExtensionActions for TestCapture {
        fn send_message(
            &self,
            msg: maho_ext_api::CustomMessage,
            _: maho_ext_api::SendMessageOptions,
        ) -> Result<(), ExtensionFailure> {
            self.0.lock().unwrap().push(msg);
            Ok(())
        }
        fn send_user_message(
            &self,
            _: maho_ext_api::UserMessageContent,
            _: maho_ext_api::SendUserMessageOptions,
        ) -> Result<(), ExtensionFailure> {
            Ok(())
        }
        fn append_entry(
            &self,
            custom_type: &str,
            _: Option<serde_json::Value>,
        ) -> Result<(), ExtensionFailure> {
            self.1.lock().unwrap().push(custom_type.into());
            Ok(())
        }
        fn get_all_tools(&self) -> Result<Vec<maho_ext_api::ToolInfo>, ExtensionFailure> {
            Ok(Vec::new())
        }
    }

    fn test_api() -> ExtensionApi {
        test_api_with_capture().0
    }

    fn test_api_with_capture() -> (ExtensionApi, Arc<TestCapture>) {
        let capture = Arc::new(TestCapture(Mutex::new(Vec::new()), Mutex::new(Vec::new())));
        let transport = maho_ext_api::ExtensionRuntime::default();
        transport.bind(capture.clone());
        let api = ExtensionApi::new(
            LoadedExtension::new("goal", "/tmp".into(), Default::default()),
            Default::default(),
            Default::default(),
            transport,
        );
        (api, capture)
    }

    fn session_entry(kind: &str, data: serde_json::Value) -> maho_ext_api::SessionEntry {
        maho_ext_api::SessionEntry {
            id: String::new(),
            parent_id: None,
            timestamp: String::new(),
            kind: kind.into(),
            data,
        }
    }

    fn user_entry() -> maho_ext_api::SessionEntry {
        session_entry(
            "message",
            serde_json::json!({"type":"message","message":{"role":"user"}}),
        )
    }

    /// Serves a fixed branch and counts the `get_branch()` reads.
    struct FixedBranch(Vec<maho_ext_api::SessionEntry>, AtomicUsize);
    impl FixedBranch {
        fn new(entries: Vec<maho_ext_api::SessionEntry>) -> Arc<Self> {
            Arc::new(Self(entries, AtomicUsize::new(0)))
        }
        fn reads(&self) -> usize {
            self.1.load(Ordering::SeqCst)
        }
    }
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
            self.1.fetch_add(1, Ordering::SeqCst);
            self.0.clone()
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }

    fn faux_end_event(text: &str, will_retry: bool) -> AgentEndEvent {
        AgentEndEvent {
            messages: vec![maho_agent::types::AgentMessage::Llm(
                maho_ai::types::Message::Assistant(Arc::new(faux_assistant_message(
                    text,
                    Default::default(),
                ))),
            )],
            will_retry,
            aborted: false,
            abort_source: None,
        }
    }

    #[test]
    fn collect_turn_end_liveness_input_from_restored_clean_end() {
        let dir = tempfile::tempdir().expect("fixture");
        let mut ctx = crate::test_context::context();
        ctx.cwd = dir.path().into();
        ctx.agent_dir = dir.path().join("agent");
        let _session = crate::test_context::bind_session(&mut ctx);
        let event = faux_end_event("completed step", false);
        let goal: Goal = serde_json::from_value(serde_json::json!({
            "id":"g1", "threadId":"s", "objective":"work", "status":"active",
            "tokensUsed":0, "timeUsedSeconds":0, "createdAt":0, "updatedAt":0
        }))
        .expect("goal fixture");
        let monitor = MonitorAwareGoalContinuation::default();
        let input = collect_turn_end_liveness_input(
            &ctx,
            (&event, &[], None),
            Some(&goal),
            Some("delivered"),
            (false, false),
            &monitor,
            1000,
        )
        .unwrap();
        assert_eq!(input.ended_by, "clean");
        assert!(!input.will_retry);
        assert!(!input.deadline_stop);
        assert_eq!(
            input.open_work,
            OpenWork::ActiveGoal {
                goal_id: "g1".into()
            }
        );
        assert_eq!(input.continuation_queued.as_deref(), Some("todo-backstop"));
    }

    #[test]
    fn collect_turn_end_liveness_input_from_restored_provider_error_end() {
        let dir = tempfile::tempdir().expect("fixture");
        let mut ctx = crate::test_context::context();
        ctx.cwd = dir.path().into();
        ctx.agent_dir = dir.path().join("agent");
        let _session = crate::test_context::bind_session(&mut ctx);
        let mut event = faux_end_event("", false);
        if let maho_agent::types::AgentMessage::Llm(maho_ai::types::Message::Assistant(
            ref mut msg,
        )) = event.messages[0]
        {
            let mut clone = (**msg).clone();
            clone.stop_reason = maho_ai::types::StopReason::Error;
            clone.error_message = Some("529 overload".into());
            *msg = Arc::new(clone);
        }
        let monitor = MonitorAwareGoalContinuation::default();
        let input = collect_turn_end_liveness_input(
            &ctx,
            (&event, &[], None),
            None,
            None,
            (true, false),
            &monitor,
            1000,
        )
        .unwrap();
        assert_eq!(input.ended_by, "provider-error");
        assert!(!input.will_retry);
        assert!(input.deadline_stop);
        assert_eq!(input.open_work, OpenWork::None);
    }

    /// senpi#3900: before the host decides, the turn-end input keeps the predicted retry; a decided
    /// continuation overrides it (`retry`, `queued`, `settled`, `required-compaction`).
    #[test]
    fn a_decided_continuation_overrides_the_predicted_retry() {
        let dir = tempfile::tempdir().expect("fixture");
        let mut ctx = crate::test_context::context();
        ctx.cwd = dir.path().into();
        ctx.agent_dir = dir.path().join("agent");
        let _session = crate::test_context::bind_session(&mut ctx);
        let monitor = MonitorAwareGoalContinuation::default();
        let predicted = faux_end_event("completed step", true);
        let pending = collect_turn_end_liveness_input(
            &ctx,
            (&predicted, &[], None),
            None,
            None,
            (false, false),
            &monitor,
            1000,
        )
        .unwrap();
        assert!(pending.will_retry);
        assert!(!pending.required_compaction);
        assert_eq!(pending.ended_by, "clean");
        for (continuation, will_retry, required_compaction) in [
            ("retry", true, false),
            ("queued", false, false),
            ("settled", false, false),
            ("required-compaction", false, true),
        ] {
            let decided = collect_turn_end_liveness_input(
                &ctx,
                (&predicted, &[], Some(continuation)),
                None,
                None,
                (false, false),
                &monitor,
                1000,
            )
            .unwrap();
            assert_eq!(decided.will_retry, will_retry, "{continuation}");
            assert_eq!(
                decided.required_compaction, required_compaction,
                "{continuation}"
            );
            assert_eq!(decided.ended_by, "clean", "{continuation}");
        }
        // An error end and an abort end keep their classification when the host decides a continuation.
        let mut errored = faux_end_event("provider failed", false);
        if let maho_agent::types::AgentMessage::Llm(maho_ai::types::Message::Assistant(
            ref mut msg,
        )) = errored.messages[0]
        {
            let mut clone = (**msg).clone();
            clone.stop_reason = maho_ai::types::StopReason::Error;
            clone.error_message = Some("529 overload".into());
            *msg = Arc::new(clone);
        }
        // The errored end keeps its retry flag: the classification must override it, or a decided end
        // would read as a provider-error retry.
        errored.will_retry = true;
        let mut aborted = faux_end_event("stopped", false);
        aborted.aborted = true;
        aborted.abort_source = Some(maho_ext_api::AbortSource::User);
        for (event, expected) in [(&errored, "provider-error"), (&aborted, "user-abort")] {
            for (continuation, will_retry) in [("retry", true), ("settled", false)] {
                let decided = collect_turn_end_liveness_input(
                    &ctx,
                    (event, &[], Some(continuation)),
                    None,
                    None,
                    (false, false),
                    &monitor,
                    1000,
                )
                .unwrap();
                assert_eq!(decided.ended_by, expected, "{continuation} of {expected}");
                assert_eq!(
                    decided.will_retry, will_retry,
                    "{continuation} of {expected}"
                );
            }
        }
    }

    #[test]
    fn a_queued_continuation_keeps_the_pending_messages_expectation_with_an_empty_queue() {
        let dir = tempfile::tempdir().expect("fixture");
        let mut ctx = crate::test_context::context();
        ctx.cwd = dir.path().into();
        ctx.agent_dir = dir.path().join("agent");
        let _session = crate::test_context::bind_session(&mut ctx);
        let monitor = MonitorAwareGoalContinuation::default();
        let event = faux_end_event("step", false);
        let expectations = |continuation: Option<&str>| {
            collect_turn_end_liveness_input(
                &ctx,
                (&event, &[], continuation),
                None,
                None,
                (false, false),
                &monitor,
                1000,
            )
            .unwrap()
            .expectations
        };
        // No queue and no continuation: nothing is expected to wake the session.
        assert!(!expectations(None).contains(&WakeExpectation::PendingMessages));
        // The host decided the end continues through a queued input; the queue may be drained
        // already, so the queued continuation still carries the pending-messages expectation.
        assert!(expectations(Some("queued")).contains(&WakeExpectation::PendingMessages));
        for settled in ["settled", "required-compaction"] {
            assert!(
                !expectations(Some(settled)).contains(&WakeExpectation::PendingMessages),
                "{settled}"
            );
        }
    }

    #[test]
    fn report_turn_end_liveness_emits_event_and_verdict() {
        let dir = tempfile::tempdir().expect("fixture");
        let mut ctx = crate::test_context::context();
        ctx.cwd = dir.path().into();
        ctx.agent_dir = dir.path().join("agent");
        ctx.goal_store_file = Some(dir.path().join("goal.json"));
        let api = test_api();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let capture = seen.clone();
        let _sub = api.events.on(
            TURN_END_LIVENESS_EVENT,
            Arc::new(move |payload| {
                capture.lock().unwrap().push(payload.clone());
            }),
        );
        let input = TurnEndLivenessInput {
            is_child_session: false,
            mode: maho_ext_api::ExtensionMode::Tui,
            ended_by: "clean".into(),
            ledger_hold: None,
            will_retry: false,
            deadline_stop: false,
            required_compaction: false,
            goal_stopped: false,
            open_work: OpenWork::None,
            continuation_queued: None,
            expectations: Vec::new(),
            budget_spent: false,
            provider_retry_at_ms: None,
        };
        report_turn_end_liveness(&api, &ctx, &input, &[]);
        let events = seen.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["sessionId"], "s");
        assert_eq!(events[0]["verdict"]["kind"], "done");
    }

    #[test]
    fn deadline_stop_pending_scans_the_passed_branch_back_to_the_newest_user_message() {
        let stop = session_entry(
            "custom",
            serde_json::json!({"type":"custom","customType":"deadline-stop",
                "data":{"kind":"inactivity","limitMs":1,"elapsedMs":2,"at":3}}),
        );
        let malformed = session_entry(
            "custom",
            serde_json::json!({"type":"custom","customType":"deadline-stop",
                "data":{"kind":"inactivity","limitMs":1}}),
        );
        assert!(!deadline_stop_pending(&[]));
        assert!(deadline_stop_pending(std::slice::from_ref(&stop)));
        assert!(deadline_stop_pending(&[user_entry(), stop.clone()]));
        assert!(!deadline_stop_pending(&[stop.clone(), user_entry()]));
        assert!(!deadline_stop_pending(&[malformed]));
    }

    #[test]
    fn collect_turn_end_liveness_input_counts_open_todos_of_the_passed_branch() {
        let dir = tempfile::tempdir().expect("fixture");
        let mut ctx = crate::test_context::context();
        ctx.cwd = dir.path().into();
        ctx.agent_dir = dir.path().join("agent");
        let _session = crate::test_context::bind_session(&mut ctx);
        // The payload carries no "type": the entry kind alone marks it a message, as before.
        let todo = session_entry(
            "message",
            serde_json::json!({"message":{"role":"toolResult","toolName":"todo","details":{
                "op":"init","storage":"memory","phases":[{"name":"Build","tasks":[
                    {"content":"Write parser","status":"in_progress"},
                    {"content":"Wire parser","status":"pending"},
                    {"content":"Plan","status":"completed"}]}]}}}),
        );
        let input = collect_turn_end_liveness_input(
            &ctx,
            (
                &faux_end_event("done", false),
                std::slice::from_ref(&todo),
                None,
            ),
            None,
            None,
            (false, false),
            &MonitorAwareGoalContinuation::default(),
            1000,
        )
        .unwrap();
        assert_eq!(input.open_work, OpenWork::OpenTodos { count: 2 });
    }

    #[test]
    fn stall_check_uses_the_passed_branch_and_reads_only_when_none_is_passed_and_stalled() {
        let input = TurnEndLivenessInput {
            is_child_session: false,
            mode: maho_ext_api::ExtensionMode::Tui,
            ended_by: "clean".into(),
            ledger_hold: None,
            will_retry: false,
            deadline_stop: false,
            required_compaction: false,
            goal_stopped: false,
            open_work: OpenWork::OpenTodos { count: 1 },
            continuation_queued: None,
            expectations: Vec::new(),
            budget_spent: false,
            provider_retry_at_ms: None,
        };
        let verdict = evaluate_turn_end_liveness(&input);
        assert!(matches!(verdict, TurnEndLivenessVerdict::Stalled { .. }));
        let done = TurnEndLivenessInput {
            open_work: OpenWork::None,
            ..input.clone()
        };
        assert_eq!(
            evaluate_turn_end_liveness(&done),
            TurnEndLivenessVerdict::Done
        );
        let stall = session_entry(
            "custom",
            serde_json::json!({"type":"custom","customType":TURN_END_LIVENESS_ENTRY_TYPE,
                "data":{"verdict":verdict}}),
        );
        for (branch, appends) in [
            (Vec::new(), 1),
            (vec![stall.clone()], 0),
            (vec![stall.clone(), user_entry()], 1),
            (vec![user_entry(), stall.clone()], 0),
        ] {
            let dir = tempfile::tempdir().expect("fixture");
            let mut ctx = crate::test_context::context();
            ctx.cwd = dir.path().into();
            ctx.agent_dir = dir.path().join("agent");

            // Passed branch: the session holds the opposite stall history and is never read.
            let opposite = if appends == 1 {
                vec![stall.clone()]
            } else {
                Vec::new()
            };
            let session = FixedBranch::new(opposite);
            ctx.session_manager = session.clone();
            let (api, capture) = test_api_with_capture();
            report_with_goal(&api, &ctx, &input, None, Some(branch.as_slice()));
            assert_eq!(capture.1.lock().unwrap().len(), appends);
            assert_eq!(session.reads(), 0);

            // No branch passed and stalled: the session branch is read once.
            let session = FixedBranch::new(branch.clone());
            ctx.session_manager = session.clone();
            let (api, capture) = test_api_with_capture();
            report_with_goal(&api, &ctx, &input, None, None);
            assert_eq!(capture.1.lock().unwrap().len(), appends);
            assert_eq!(session.reads(), 1);

            // No branch passed and not stalled: nothing is read or appended.
            let session = FixedBranch::new(branch.clone());
            ctx.session_manager = session.clone();
            let (api, capture) = test_api_with_capture();
            report_with_goal(&api, &ctx, &done, None, None);
            assert!(capture.1.lock().unwrap().is_empty());
            assert_eq!(session.reads(), 0);
        }
    }

    #[test]
    fn collect_and_report_restored_turn_end_liveness_with_bound_collector() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = crate::test_context::context();
        ctx.cwd = dir.path().into();
        ctx.agent_dir = dir.path().join("agent");
        ctx.goal_store_file = Some(dir.path().join("goal.json"));
        let reference = crate::store_ref::context_goal_store_ref(&ctx);
        let service = Arc::new(crate::lifecycle_facts::GoalLifecycleCollector::default());
        crate::lifecycle_facts::bind_session_lifecycle(&reference, &service);
        let restored = faux_end_event("restored message", false);
        let input = TurnEndLivenessInput {
            is_child_session: false,
            mode: maho_ext_api::ExtensionMode::Tui,
            ended_by: "clean".into(),
            ledger_hold: None,
            will_retry: false,
            deadline_stop: false,
            required_compaction: false,
            goal_stopped: false,
            open_work: OpenWork::None,
            continuation_queued: None,
            expectations: Vec::new(),
            budget_spent: false,
            provider_retry_at_ms: None,
        };
        let input_clone = input.clone();
        service.register_goal_lifecycle_collector(Arc::new(move |restored_end, _goal| {
            assert!(restored_end.is_some());
            crate::lifecycle_facts::GoalLifecycleFacts {
                goal: None,
                input: Some(input_clone.clone()),
                todo_outcome: Some("delivered".into()),
            }
        }));
        let api = test_api();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let capture = seen.clone();
        let _sub = api.events.on(
            TURN_END_LIVENESS_EVENT,
            Arc::new(move |payload| {
                capture.lock().unwrap().push(payload.clone());
            }),
        );
        let verdict = collect_and_report_restored_turn_end_liveness(&api, &ctx, &restored, None);
        assert_eq!(verdict, Some(TurnEndLivenessVerdict::Done));
        let events = seen.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["verdict"]["kind"], "done");
    }
}
