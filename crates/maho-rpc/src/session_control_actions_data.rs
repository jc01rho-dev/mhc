//! The session-control answers a multi-session host and a terminal control endpoint share (senpi
//! `rpc/session-control-actions-data.ts`): the model catalog, the thinking-level refusal, and the
//! `interrupt` outcome.
use maho_ai::types::ModelThinkingLevel;
use maho_core::agent_session::AgentSession;
use maho_ext_api::RunBackgroundStopOutcome;
use serde::Serialize;
use serde_json::{Value, json};
use std::future::Future;

/// The refusal of a level the active model cannot run; callers match this text.
pub fn unsupported_thinking_level(level: &Value) -> String {
    let level = match level {
        Value::String(text) => text.clone(),
        Value::Null => "null".into(),
        other => other.to_string(),
    };
    format!("Thinking level {level} is not supported by the active model.")
}

/// `get_available_models`: each model with the values the session itself acts on (#3666), a models.json or
/// extension definition may declare the priority pairing without putting it on the model.
pub fn available_models_data(session: &AgentSession) -> Value {
    let registry = session.model_registry();
    let thinking_enabled = session.thinking_level() != ModelThinkingLevel::Off;
    let models: Vec<Value> = registry
        .get_available()
        .into_iter()
        .map(|model| {
            let mut value = json!(model);
            if let Some(tier) = registry.get_service_tier(&model) {
                value["serviceTier"] = json!(tier);
            }
            if let Some(upstream) = registry.get_upstream_model_id(&model) {
                value["upstreamModelId"] = json!(upstream);
            }
            value["supportedThinkingLevels"] = json!(
                maho_core::thinking_levels::get_supported_thinking_levels(&model)
            );
            value["supportsAssistantPrefill"] = json!(
                maho_ai::model::model_supports_assistant_prefill(&model, thinking_enabled)
            );
            value
        })
        .collect();
    json!({ "models": models })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InterruptOutcome {
    pub interrupted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// Present when the caller asked `background: "stop"`: the interrupted turn's background jobs it stopped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<RunBackgroundStopOutcome>,
}

/// `interrupt { turnId?, background? }`: stops the running turn and only that. An idle session answers
/// `interrupted: false`; so does a `turnId` naming a turn that is no longer the running one, which then
/// answers the running turn's id. `stop` resolves once the turn has stopped; with `background: "stop"` the
/// background jobs that turn started are stopped after it, and the answer names them. Delegated tasks are
/// stopped only when the interrupted turn started them; bash jobs and detached eval cells keep senpi#7862's
/// whole-set stop.
pub async fn interrupt_running_turn<F, Fut>(
    session: &AgentSession,
    requested_turn_id: Option<&Value>,
    background: Option<&str>,
    stop: F,
) -> InterruptOutcome
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = ()>,
{
    let turn_id = session.external_admission().turn_epoch().to_string();
    let turn_started_at_ms = session.turn_started_at_ms();
    decide_interrupt(
        session.is_streaming() || session.retry_attempt() != 0,
        turn_id,
        requested_turn_id,
        background == Some("stop"),
        stop,
        |turn_id| async move { stop_turn_background(session, &turn_id, turn_started_at_ms).await },
        || async move { stop_bash_and_eval_background(session).await },
    )
    .await
}

/// The interrupted turn's registered run-jobs and the delegated tasks it started. Tasks carry no turn id, only
/// a start time, so they are left alone when that time is unknown or a later run has begun.
async fn stop_turn_background(
    session: &AgentSession,
    turn_id: &str,
    turn_started_at_ms: u64,
) -> RunBackgroundStopOutcome {
    let same_turn = session.external_admission().turn_epoch().to_string() == turn_id;
    let tasks = if same_turn && turn_started_at_ms != 0 {
        stop_task_background_jobs(&session.session_id(), turn_started_at_ms)
    } else {
        RunBackgroundStopOutcome::default()
    };
    merge_stop_outcomes(session.stop_run_background_jobs(turn_id).await, tasks)
}

/// The registered bash jobs, turn and whole set merged in that order (senpi `mergeStopOutcomes`).
pub fn merge_stop_outcomes(
    first: RunBackgroundStopOutcome,
    second: RunBackgroundStopOutcome,
) -> RunBackgroundStopOutcome {
    RunBackgroundStopOutcome {
        stopped: first.stopped.into_iter().chain(second.stopped).collect(),
        failed: first.failed.into_iter().chain(second.failed).collect(),
    }
}

/// senpi `stopBackgroundSet`: every background bash session (the registered run-jobs, whichever turn started them)
/// and every detached eval cell, each named as it stopped (senpi#7862), then every delegated task of this
/// session. Stopped work never starts a turn.
pub async fn stop_background_set(session: &AgentSession) -> RunBackgroundStopOutcome {
    let local = stop_bash_and_eval_background(session).await;
    merge_stop_outcomes(local, stop_task_background_jobs(&session.session_id(), 0))
}

/// [`stop_background_set`] without the delegated tasks: an interrupt stops those by turn
/// ([`stop_turn_background`]).
async fn stop_bash_and_eval_background(session: &AgentSession) -> RunBackgroundStopOutcome {
    let bash = session.stop_all_run_background_jobs().await;
    let cells = stop_eval_cells(session).await;
    merge_stop_outcomes(bash, cells)
}

/// The delegated background tasks (`maho-task`) this session started at or after `since_ms`, stopped through
/// the `maho-ext-api` registry and named as `task` jobs.
fn stop_task_background_jobs(session_id: &str, since_ms: u64) -> RunBackgroundStopOutcome {
    let stopped = maho_ext_api::stop_background_jobs(session_id, since_ms)
        .into_iter()
        .map(|job| maho_ext_api::StoppedRunBackgroundJob {
            kind: maho_ext_api::RunBackgroundJobKind::Task,
            id: job.id,
            description: Some(job.description),
        })
        .collect();
    RunBackgroundStopOutcome {
        stopped,
        failed: Vec::new(),
    }
}

/// codemode's handler for the engine's background stop; the name is the cross-package contract.
const EVAL_CELLS_STOP_ALL: &str = "eval_cells.stop_all";

/// A session without codemode has no cells to stop, and answers nothing. Any other failure is real: it is named in
/// `failed` rather than silently read as "no cells", so a stop that did not happen is never reported as an empty set.
async fn stop_eval_cells(session: &AgentSession) -> RunBackgroundStopOutcome {
    if !session
        .extension_runner_has_rpc_handler(EVAL_CELLS_STOP_ALL)
        .await
    {
        return RunBackgroundStopOutcome::default();
    }
    let answer = match session
        .extension_runner_request(EVAL_CELLS_STOP_ALL, serde_json::json!({}))
        .await
    {
        Ok(answer) => answer,
        Err(failure) => {
            return RunBackgroundStopOutcome {
                stopped: Vec::new(),
                failed: vec![maho_ext_api::FailedRunBackgroundJob {
                    job: maho_ext_api::StoppedRunBackgroundJob {
                        kind: maho_ext_api::RunBackgroundJobKind::EvalCell,
                        id: EVAL_CELLS_STOP_ALL.to_owned(),
                        description: None,
                    },
                    reason: failure,
                }],
            };
        }
    };
    parse_eval_stop(&answer)
}

/// The set codemode's `eval_cells.stop_all` answered, read at the package boundary (senpi `parseEvalStop`): an
/// entry of the wrong shape is dropped, never guessed at, and a failed entry without a reason reads as `stop failed`.
fn parse_eval_stop(answer: &Value) -> RunBackgroundStopOutcome {
    let entries = |key: &str| -> Vec<Value> {
        answer[key]
            .as_array()
            .map(|list| {
                list.iter()
                    .filter(|entry| entry.is_object())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    };
    let cell = |entry: &Value| -> Option<maho_ext_api::StoppedRunBackgroundJob> {
        Some(maho_ext_api::StoppedRunBackgroundJob {
            kind: maho_ext_api::RunBackgroundJobKind::EvalCell,
            id: entry["cellId"].as_str()?.to_owned(),
            description: entry["summary"].as_str().map(str::to_owned),
        })
    };
    RunBackgroundStopOutcome {
        stopped: entries("stopped").iter().filter_map(cell).collect(),
        failed: entries("failed")
            .iter()
            .filter_map(|entry| {
                Some(maho_ext_api::FailedRunBackgroundJob {
                    job: cell(entry)?,
                    reason: entry["reason"].as_str().unwrap_or("stop failed").to_owned(),
                })
            })
            .collect(),
    }
}

async fn decide_interrupt<F, Fut, G, GFut, A, AFut>(
    running: bool,
    turn_id: String,
    requested_turn_id: Option<&Value>,
    stops_background: bool,
    stop: F,
    mut stop_background: G,
    stop_all_background: A,
) -> InterruptOutcome
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = ()>,
    G: FnMut(String) -> GFut,
    GFut: Future<Output = RunBackgroundStopOutcome>,
    A: FnOnce() -> AFut,
    AFut: Future<Output = RunBackgroundStopOutcome>,
{
    // senpi#7862 `interruptRunningTurn`: with `background: "stop"` the session's whole background set is stopped as
    // well, TURN OR NO TURN. An idle session and a stale `turnId` therefore still stop it and name what stopped.
    let nothing = stops_background.then_some(RunBackgroundStopOutcome::default());
    if !running {
        return InterruptOutcome {
            interrupted: false,
            turn_id: None,
            background: match nothing {
                Some(_) => Some(stop_all_background().await),
                None => None,
            },
        };
    }
    if let Some(Value::String(requested)) = requested_turn_id
        && *requested != turn_id
    {
        let whole = match nothing {
            Some(_) => Some(stop_all_background().await),
            None => None,
        };
        return InterruptOutcome {
            interrupted: false,
            turn_id: Some(turn_id),
            background: whole,
        };
    }
    if !stops_background {
        stop().await;
        return InterruptOutcome {
            interrupted: true,
            turn_id: Some(turn_id),
            background: None,
        };
    }
    // senpi#7986: the turn's current jobs are taken before the abort starts, so eval cells the turn's
    // own abort would end are still named. `RunBackgroundJobs::stop` takes the turn's jobs synchronously
    // under its lock before its first await, so one pinned poll of `stop_background` applies that take
    // explicitly instead of relying on `tokio::join!` poll order; the remaining stop work then runs
    // concurrently with `stop()`. A post-stop pass catches any job registered between the initial take
    // and abort settling (#391); #337 then stops the rest of the session's set (senpi#7862).
    let mut first_pass = Box::pin(stop_background(turn_id.clone()));
    let mut background = match futures::poll!(&mut first_pass) {
        std::task::Poll::Ready(outcome) => {
            stop().await;
            outcome
        }
        std::task::Poll::Pending => {
            let (outcome, ()) = tokio::join!(first_pass, stop());
            outcome
        }
    };
    let late = stop_background(turn_id.clone()).await;
    for job in late.stopped {
        if !background
            .stopped
            .iter()
            .any(|existing| existing.kind == job.kind && existing.id == job.id)
        {
            background.stopped.push(job);
        }
    }
    for failure in late.failed {
        if !background.failed.iter().any(|existing| {
            existing.job.kind == failure.job.kind && existing.job.id == failure.job.id
        }) {
            background.failed.push(failure);
        }
    }
    // senpi#7862 `stopBackgroundSet`: every remaining job and detached eval cell, so an interrupt ends
    // the session's whole background set and not only the interrupted turn's jobs.
    background = merge_stop_outcomes(background, stop_all_background().await);
    InterruptOutcome {
        interrupted: true,
        turn_id: Some(turn_id),
        background: Some(background),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ext_api::{RunBackgroundJobKind, StoppedRunBackgroundJob};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn no_background(_turn_id: String) -> std::future::Ready<RunBackgroundStopOutcome> {
        std::future::ready(RunBackgroundStopOutcome::default())
    }

    fn no_whole_set() -> std::future::Ready<RunBackgroundStopOutcome> {
        std::future::ready(RunBackgroundStopOutcome::default())
    }

    #[test]
    fn the_refusal_text_names_the_level() {
        assert_eq!(
            unsupported_thinking_level(&json!("xhigh")),
            "Thinking level xhigh is not supported by the active model."
        );
    }

    #[tokio::test]
    async fn idle_and_stale_turns_are_not_interrupted() {
        let stopped = AtomicBool::new(false);
        let idle = decide_interrupt(
            false,
            "3".into(),
            None,
            false,
            || async { stopped.store(true, Ordering::SeqCst) },
            no_background,
            no_whole_set,
        )
        .await;
        assert_eq!(
            idle,
            InterruptOutcome {
                interrupted: false,
                turn_id: None,
                background: None
            }
        );
        let stale = decide_interrupt(
            true,
            "3".into(),
            Some(&json!("2")),
            false,
            || async { stopped.store(true, Ordering::SeqCst) },
            no_background,
            no_whole_set,
        )
        .await;
        assert_eq!(
            stale,
            InterruptOutcome {
                interrupted: false,
                turn_id: Some("3".into()),
                background: None
            }
        );
        assert!(!stopped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn the_running_turn_is_stopped_for_a_matching_or_absent_id() {
        let stopped = AtomicBool::new(false);
        let background_stopped = AtomicBool::new(false);
        let outcome = decide_interrupt(
            true,
            "3".into(),
            Some(&json!("3")),
            false,
            || async { stopped.store(true, Ordering::SeqCst) },
            |_| async {
                background_stopped.store(true, Ordering::SeqCst);
                RunBackgroundStopOutcome::default()
            },
            no_whole_set,
        )
        .await;
        assert_eq!(
            serde_json::to_value(&outcome).expect("wire"),
            json!({"interrupted":true,"turnId":"3"})
        );
        assert!(stopped.load(Ordering::SeqCst));
        assert!(!background_stopped.load(Ordering::SeqCst));
        // A non-string turnId does not name a turn.
        let any = decide_interrupt(
            true,
            "3".into(),
            Some(&json!(3)),
            false,
            || async {},
            no_background,
            no_whole_set,
        )
        .await;
        assert!(any.interrupted);
    }

    #[tokio::test]
    async fn background_stop_takes_the_turns_jobs_before_its_abort_starts() {
        let log = std::sync::Mutex::new(Vec::new());
        let log = &log;
        let outcome = decide_interrupt(
            true,
            "3".into(),
            Some(&json!("3")),
            true,
            || async move { log.lock().expect("log").push("turn".to_owned()) },
            |turn_id| async move {
                log.lock()
                    .expect("log")
                    .push(format!("background of {turn_id}"));
                RunBackgroundStopOutcome {
                    stopped: vec![StoppedRunBackgroundJob {
                        kind: RunBackgroundJobKind::Bash,
                        id: "bash_1".into(),
                        description: Some("sleep 60".into()),
                    }],
                    failed: Vec::new(),
                }
            },
            || async move {
                log.lock().expect("log").push("whole set".to_owned());
                RunBackgroundStopOutcome {
                    stopped: vec![StoppedRunBackgroundJob {
                        kind: RunBackgroundJobKind::EvalCell,
                        id: "cell_1".into(),
                        description: None,
                    }],
                    failed: Vec::new(),
                }
            },
        )
        .await;
        // senpi#7986: the turn's jobs are taken before abort begins, the turn abort runs, a post-stop
        // pass catches any job registered while abort was in flight (deduplicated), then the rest of
        // the session's set stops (senpi#7862).
        let events = log.lock().expect("log").clone();
        assert_eq!(
            events,
            ["background of 3", "turn", "background of 3", "whole set"]
        );
        assert_eq!(
            serde_json::to_value(&outcome).expect("wire"),
            json!({
                "interrupted": true,
                "turnId": "3",
                "background": {
                    "stopped": [
                        {"kind": "bash", "id": "bash_1", "description": "sleep 60"},
                        {"kind": "eval_cell", "id": "cell_1"}
                    ],
                    "failed": []
                }
            })
        );
    }

    /// senpi#7986 review: a job registered while turn abort is still running is caught by the
    /// post-stop pass and merged alongside jobs captured before abort began.
    #[tokio::test]
    async fn late_background_job_registered_during_abort_is_still_stopped_and_named() {
        let pass = std::sync::atomic::AtomicUsize::new(0);
        let pass = &pass;
        let outcome = decide_interrupt(
            true,
            "3".into(),
            None,
            true,
            || async {},
            move |_turn_id| async move {
                if pass.fetch_add(1, Ordering::SeqCst) == 0 {
                    RunBackgroundStopOutcome {
                        stopped: vec![StoppedRunBackgroundJob {
                            kind: RunBackgroundJobKind::EvalCell,
                            id: "cell-1".into(),
                            description: Some("watch the page".into()),
                        }],
                        failed: Vec::new(),
                    }
                } else {
                    RunBackgroundStopOutcome {
                        stopped: vec![
                            StoppedRunBackgroundJob {
                                kind: RunBackgroundJobKind::EvalCell,
                                id: "cell-1".into(),
                                description: Some("watch the page".into()),
                            },
                            StoppedRunBackgroundJob {
                                kind: RunBackgroundJobKind::Bash,
                                id: "bash-late".into(),
                                description: Some("late spawn".into()),
                            },
                        ],
                        failed: Vec::new(),
                    }
                }
            },
            no_whole_set,
        )
        .await;
        assert_eq!(
            serde_json::to_value(&outcome).expect("wire")["background"]["stopped"],
            json!([
                {"kind": "eval_cell", "id": "cell-1", "description": "watch the page"},
                {"kind": "bash", "id": "bash-late", "description": "late spawn"}
            ])
        );
    }

    /// senpi#7862 review 5: `interrupt { background: "stop" }` stops the whole set on an idle session and on a
    /// stale `turnId` too - the upstream `interruptRunningTurn` calls `stopBackgroundSet` before either refusal
    /// (packages/coding-agent/src/modes/rpc/session-control-actions-data.ts, `set()` in the idle and stale
    /// returns) - and names what it stopped.
    /// senpi#7862 review 1: the answer codemode gives is parsed at the package boundary exactly as upstream's
    /// `parseEvalStop` does - an entry of the wrong shape is dropped, never guessed at, and a missing reason falls
    /// back to its default - so an eval cell is named in the outcome the engine reports.
    #[test]
    fn the_eval_cell_answer_is_parsed_at_the_package_boundary() {
        let outcome = parse_eval_stop(&json!({
            "stopped": [
                {"cellId": "cell_1", "summary": "detached eval cell cell_1"},
                {"summary": "no id at all"},
                {"cellId": 7},
            ],
            "failed": [
                {"cellId": "cell_2", "reason": "kernel did not answer"},
                {"cellId": "cell_3"},
                {"reason": "no id at all"},
            ],
        }));
        assert_eq!(
            serde_json::to_value(&outcome).expect("wire"),
            json!({
                "stopped": [{"kind": "eval_cell", "id": "cell_1", "description": "detached eval cell cell_1"}],
                "failed": [
                    {"kind": "eval_cell", "id": "cell_2", "reason": "kernel did not answer"},
                    {"kind": "eval_cell", "id": "cell_3", "reason": "stop failed"},
                ]
            })
        );
        // An answer that is not an object at all is the empty set, never an error.
        assert_eq!(
            serde_json::to_value(parse_eval_stop(&json!("not an object"))).expect("wire"),
            json!({"stopped": [], "failed": []})
        );
    }

    #[tokio::test]
    async fn an_idle_or_stale_interrupt_stops_the_whole_set_and_names_it() {
        fn one_bash() -> std::future::Ready<RunBackgroundStopOutcome> {
            std::future::ready(RunBackgroundStopOutcome {
                stopped: vec![StoppedRunBackgroundJob {
                    kind: RunBackgroundJobKind::Bash,
                    id: "bash_1".into(),
                    description: Some("sleep 60".into()),
                }],
                failed: Vec::new(),
            })
        }
        let idle = decide_interrupt(
            false,
            "3".into(),
            None,
            true,
            || async { panic!("an idle interrupt stops no turn") },
            no_background,
            one_bash,
        )
        .await;
        assert_eq!(
            serde_json::to_value(&idle).expect("wire"),
            json!({
                "interrupted": false,
                "background": {"stopped": [{"kind": "bash", "id": "bash_1", "description": "sleep 60"}], "failed": []}
            })
        );
        let stale = decide_interrupt(
            true,
            "3".into(),
            Some(&json!("2")),
            true,
            || async { panic!("a stale interrupt stops no turn") },
            no_background,
            one_bash,
        )
        .await;
        assert_eq!(
            serde_json::to_value(&stale).expect("wire"),
            json!({
                "interrupted": false,
                "turnId": "3",
                "background": {"stopped": [{"kind": "bash", "id": "bash_1", "description": "sleep 60"}], "failed": []}
            })
        );
    }

    #[tokio::test]
    async fn an_idle_or_stale_interrupt_answers_an_empty_stop_list_when_background_was_asked() {
        let idle = decide_interrupt(
            false,
            "3".into(),
            None,
            true,
            || async {},
            no_background,
            no_whole_set,
        )
        .await;
        assert_eq!(
            serde_json::to_value(&idle).expect("wire"),
            json!({"interrupted": false, "background": {"stopped": [], "failed": []}})
        );
        let stale = decide_interrupt(
            true,
            "3".into(),
            Some(&json!("2")),
            true,
            || async {},
            no_background,
            no_whole_set,
        )
        .await;
        assert_eq!(
            serde_json::to_value(&stale).expect("wire"),
            json!({"interrupted": false, "turnId": "3", "background": {"stopped": [], "failed": []}})
        );
    }

    struct FakeTaskJobs(std::sync::Mutex<Vec<(String, maho_ext_api::BackgroundJob)>>);

    impl maho_ext_api::BackgroundJobs for FakeTaskJobs {
        fn running(&self, session_id: &str, since_ms: u64) -> Vec<maho_ext_api::BackgroundJob> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .filter(|(owner, job)| owner == session_id && job.started_at_ms >= since_ms)
                .map(|(_, job)| job.clone())
                .collect()
        }
        fn stop(&self, session_id: &str, job_id: &str) -> bool {
            let mut jobs = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let before = jobs.len();
            jobs.retain(|(owner, job)| !(owner == session_id && job.id == job_id));
            jobs.len() < before
        }
    }

    fn task_job(id: &str, started_at_ms: u64) -> maho_ext_api::BackgroundJob {
        maho_ext_api::BackgroundJob {
            id: id.to_owned(),
            description: format!("job {id}"),
            started_at_ms,
        }
    }

    /// The job registry is process-wide: this empties a test's jobs again, also when an assertion fails.
    struct RegisteredTaskJobs(std::sync::Arc<FakeTaskJobs>);

    impl Drop for RegisteredTaskJobs {
        fn drop(&mut self) {
            self.0
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        }
    }

    fn register_task_jobs(
        kind: &str,
        jobs: Vec<(String, maho_ext_api::BackgroundJob)>,
    ) -> RegisteredTaskJobs {
        let fake = std::sync::Arc::new(FakeTaskJobs(std::sync::Mutex::new(jobs)));
        maho_ext_api::register_background_jobs(kind, fake.clone());
        RegisteredTaskJobs(fake)
    }

    fn task_ids(owner: &str) -> Vec<String> {
        maho_ext_api::running_background_jobs(owner, 0)
            .into_iter()
            .map(|job| job.id)
            .collect()
    }

    fn stopped_task(id: &str) -> RunBackgroundStopOutcome {
        RunBackgroundStopOutcome {
            stopped: vec![StoppedRunBackgroundJob {
                kind: RunBackgroundJobKind::Task,
                id: id.into(),
                description: Some(format!("job {id}")),
            }],
            failed: Vec::new(),
        }
    }

    fn hold_call() -> maho_ai::types::AssistantMessage {
        use maho_ai::providers::faux::{FauxAssistantMessageOptions, faux_assistant_message};
        use maho_ai::types::{ContentBlock, StopReason, ToolCall};

        faux_assistant_message(
            vec![ContentBlock::ToolCall(ToolCall {
                id: "call-hold".into(),
                name: "hold".into(),
                arguments: Default::default(),
                ..Default::default()
            })],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )
    }

    /// A `hold` tool that reports its start and runs until its turn is aborted.
    fn hold_tool(started: tokio::sync::mpsc::UnboundedSender<()>) -> maho_agent::types::AgentTool {
        maho_agent::types::AgentTool {
            label: "hold".into(),
            prepare_arguments: None,
            execute: std::sync::Arc::new(move |_, _, signal, _| {
                let started = started.clone();
                Box::pin(async move {
                    started.send(()).expect("tool start receiver");
                    signal.expect("cancellation signal").cancelled().await;
                    maho_agent::types::AgentToolResult::text("aborted")
                })
            }),
            replay: None,
            execution_mode: None,
            tool: maho_ai::types::Tool {
                name: "hold".into(),
                description: "Hold".into(),
                parameters: json!({"type": "object"}),
                output_schema: None,
                freeform: None,
                constrained_sampling: None,
            },
        }
    }

    const DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

    async fn interrupt_with_background_stop(session: &AgentSession) -> InterruptOutcome {
        let aborting = session.clone();
        tokio::time::timeout(
            DEADLINE,
            interrupt_running_turn(session, None, Some("stop"), || async move {
                aborting.abort().await;
            }),
        )
        .await
        .expect("interrupt deadline")
    }

    #[tokio::test]
    async fn an_interrupt_stops_only_the_tasks_the_interrupted_turn_started() {
        use maho_ai::providers::faux::{FauxAssistantMessageOptions, faux_assistant_message};
        use maho_test_support::faux::FauxScript;
        use maho_test_support::faux_session::FauxSession;

        let native = FauxSession::new(FauxScript {
            name: "interrupt-turn-tasks".into(),
            prompt: String::new(),
            responses: Vec::new(),
        })
        .with_native_responses(vec![
            hold_call(),
            faux_assistant_message("unreached", FauxAssistantMessageOptions::default()),
        ])
        .run_native_handle()
        .await
        .expect("native session");
        let session = native.agent_session().clone();
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        session.agent().set_tools(vec![hold_tool(started_tx)]);
        let prompting = session.clone();
        let prompt =
            tokio::spawn(async move { prompting.prompt("delegate", Default::default()).await });
        tokio::time::timeout(DEADLINE, started_rx.recv())
            .await
            .expect("tool start deadline")
            .expect("tool started");

        let session_id = session.session_id();
        let neighbour = format!("{session_id}-neighbour");
        let during_turn = maho_ai::utils::diagnostics::now_ms() as u64;
        let _jobs = register_task_jobs(
            "maho-rpc-interrupt-turn-test",
            vec![
                (session_id.clone(), task_job("earlier-turn", 1)),
                (session_id.clone(), task_job("this-turn", during_turn)),
                (neighbour.clone(), task_job("neighbour", during_turn)),
            ],
        );

        let outcome = interrupt_with_background_stop(&session).await;
        assert!(outcome.interrupted);
        assert_eq!(outcome.background, Some(stopped_task("this-turn")));
        tokio::time::timeout(DEADLINE, prompt)
            .await
            .expect("prompt deadline")
            .expect("prompt task")
            .expect("prompt result");

        let idle = interrupt_running_turn(&session, None, Some("stop"), || async {}).await;
        assert!(!idle.interrupted);
        assert_eq!(idle.background, Some(RunBackgroundStopOutcome::default()));
        assert_eq!(task_ids(&session_id), ["earlier-turn"]);
        assert_eq!(task_ids(&neighbour), ["neighbour"]);

        // The public whole-set stop takes every delegated task of the session, whichever turn started it.
        let whole = stop_background_set(&session).await;
        assert_eq!(whole, stopped_task("earlier-turn"));
        assert!(task_ids(&session_id).is_empty());
        assert_eq!(task_ids(&neighbour), ["neighbour"]);
    }

    #[tokio::test]
    async fn an_interrupted_retry_still_stops_the_tasks_its_failed_attempt_started() {
        use maho_ai::providers::faux::{FauxAssistantMessageOptions, faux_assistant_message};
        use maho_ai::types::StopReason;
        use maho_ext_api::{AgentEvent, AgentSessionEvent};
        use maho_test_support::faux::FauxScript;
        use maho_test_support::faux_session::FauxSession;

        let native = FauxSession::new(FauxScript {
            name: "interrupt-retried-turn-tasks".into(),
            prompt: String::new(),
            responses: Vec::new(),
        })
        .with_settings(json!({"retry": {"enabled": true, "maxRetries": 1, "baseDelayMs": 20}}))
        .with_native_responses(vec![
            faux_assistant_message(
                "",
                FauxAssistantMessageOptions {
                    stop_reason: Some(StopReason::Error),
                    error_message: Some("overloaded_error".into()),
                    ..Default::default()
                },
            ),
            hold_call(),
            faux_assistant_message("unreached", FauxAssistantMessageOptions::default()),
        ])
        .run_native_handle()
        .await
        .expect("native session");
        let session = native.agent_session().clone();
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        session.agent().set_tools(vec![hold_tool(started_tx)]);
        let (turn_tx, mut turn_rx) = tokio::sync::mpsc::unbounded_channel::<u64>();
        let (delay_tx, mut delay_rx) = tokio::sync::mpsc::unbounded_channel::<u64>();
        let observed = session.clone();
        let _subscription = session.subscribe(std::sync::Arc::new(
            move |event: &AgentSessionEvent| match event {
                AgentSessionEvent::Agent(AgentEvent::AgentStart) => {
                    turn_tx
                        .send(observed.turn_started_at_ms())
                        .expect("turn start receiver");
                }
                AgentSessionEvent::AutoRetryStart { delay_ms, .. } => {
                    delay_tx.send(*delay_ms).expect("retry delay receiver");
                }
                _ => {}
            },
        ));
        let prompting = session.clone();
        let prompt =
            tokio::spawn(async move { prompting.prompt("delegate", Default::default()).await });
        tokio::time::timeout(DEADLINE, started_rx.recv())
            .await
            .expect("tool start deadline")
            .expect("tool started");

        let first_attempt = tokio::time::timeout(DEADLINE, turn_rx.recv())
            .await
            .expect("first attempt deadline")
            .expect("first attempt");
        assert_ne!(first_attempt, 0);
        // A restamped retry would read at least the backoff later than the attempt it continues.
        let delay_ms = tokio::time::timeout(DEADLINE, delay_rx.recv())
            .await
            .expect("retry deadline")
            .expect("the attempt was retried");
        assert!(delay_ms > 0);
        let retried = tokio::time::timeout(DEADLINE, turn_rx.recv())
            .await
            .expect("retry start deadline")
            .expect("the retry started");
        assert_eq!(retried, first_attempt);
        let session_id = session.session_id();
        let _jobs = register_task_jobs(
            "maho-rpc-interrupt-retry-test",
            vec![(session_id.clone(), task_job("first-attempt", first_attempt))],
        );

        let outcome = interrupt_with_background_stop(&session).await;
        assert_eq!(outcome.background, Some(stopped_task("first-attempt")));
        tokio::time::timeout(DEADLINE, prompt)
            .await
            .expect("prompt deadline")
            .expect("prompt task")
            .expect("prompt result");
    }
}
