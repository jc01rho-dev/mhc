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
/// background jobs that turn started are stopped after it, and the answer names them.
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
    decide_interrupt(
        session.is_streaming() || session.retry_attempt() != 0,
        turn_id,
        requested_turn_id,
        background == Some("stop"),
        stop,
        |turn_id| async move { session.stop_run_background_jobs(&turn_id).await },
        || async move { stop_background_set(session).await },
    )
    .await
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
/// and every detached eval cell, each named as it stopped (senpi#7862). Stopped work never starts a turn.
pub async fn stop_background_set(session: &AgentSession) -> RunBackgroundStopOutcome {
    let bash = session.stop_all_run_background_jobs().await;
    let cells = stop_eval_cells(session).await;
    merge_stop_outcomes(bash, cells)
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
    stop_background: G,
    stop_all_background: A,
) -> InterruptOutcome
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = ()>,
    G: FnOnce(String) -> GFut,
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
    stop().await;
    let background = if stops_background {
        // senpi#7862 `stopBackgroundSet`: the turn's own jobs first, then every remaining job and detached eval
        // cell, so an interrupt ends the session's whole background set and not only the interrupted turn's jobs.
        let turn_jobs = stop_background(turn_id.clone()).await;
        let rest = stop_all_background().await;
        Some(merge_stop_outcomes(turn_jobs, rest))
    } else {
        None
    };
    InterruptOutcome {
        interrupted: true,
        turn_id: Some(turn_id),
        background,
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
    async fn background_stop_runs_after_the_turn_stopped_and_names_what_it_stopped() {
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
        // The interrupted turn's jobs stop first, then the rest of the session's set (senpi#7862).
        assert_eq!(
            *log.lock().expect("log"),
            ["turn", "background of 3", "whole set"]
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
}
