//! `runners/rpc/turn-outcome.ts`: derive one turn's [`RunnerOutcome`] from RPC wire facts.
//!
//! Every event arrives as untrusted JSON, so hostile shapes degrade to terminal errors instead of
//! panicking.

use serde_json::Value;

use crate::manager::credential_failure::usage_limit_scope;
use crate::runners::in_process::child_handle::RunnerExit;
use crate::runners::rpc::exit_mapping::map_exit_outcome_to_error;
use crate::runners::types::ChildExitOutcome;
use crate::runners::{RunnerFailure, RunnerFailureKind, RunnerOutcome};

/// A prompt command that failed before the turn started.
pub fn prompt_failure_outcome(message: &str) -> RunnerOutcome {
    RunnerOutcome::error(RunnerFailureKind::ChildPromptFailed, message)
}

/// The reset clock of a model usage limit, read off the failed turn's `turn_end` message.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnLimitReset {
    provider: String,
    model: String,
    timestamp: f64,
    clock: String,
}

/// Holds the clock of the current turn between its `turn_end` and its `agent_end`.
#[derive(Debug, Default)]
pub struct TurnLimitTracker(Option<TurnLimitReset>);

impl TurnLimitTracker {
    pub fn observe(&mut self, event: &Value) {
        match event.get("type").and_then(Value::as_str) {
            Some("agent_start" | "turn_start" | "agent_idle") => self.0 = None,
            Some("turn_end") => self.0 = event.get("message").and_then(turn_limit_reset),
            _ => {}
        }
    }

    pub fn take(&mut self) -> Option<TurnLimitReset> {
        self.0.take()
    }
}

static RESET_CLOCK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r#"(?i)\bresets? +(?:at +)?((?:0?[1-9]|1[0-2])(?::[0-5]\d)? ?[ap]m|(?:[01]?\d|2[0-3]):[0-5]\d)(?: *[.;,")}]| *$)"#,
    )
    .expect("static reset clock")
});

/// Senpi can narrow a gateway limit to one model at agent_end. Its safe explanation then omits the
/// provider's clock (omo#17374). Keep only a clock from turn_end, never the diagnostic around it.
pub fn turn_limit_reset(message: &Value) -> Option<TurnLimitReset> {
    if !is_assistant(message) || message.get("stopReason")?.as_str() != Some("error") {
        return None;
    }
    let provider = message
        .get("provider")?
        .as_str()
        .filter(|id| !id.is_empty())?;
    let model = message.get("model")?.as_str().filter(|id| !id.is_empty())?;
    let timestamp = message.get("timestamp")?.as_f64()?;
    let error_message = message.get("errorMessage")?.as_str()?;
    usage_limit_scope(error_message)?;
    let clock = RESET_CLOCK.captures(error_message)?.get(1)?.as_str();
    Some(TurnLimitReset {
        provider: provider.to_string(),
        model: model.to_string(),
        timestamp,
        clock: clock.to_string(),
    })
}

fn model_limit_message(assistant: &Value, reset: &TurnLimitReset) -> Option<String> {
    let (provider, model) = (&reset.provider, &reset.model);
    if assistant.get("provider")?.as_str() != Some(provider)
        || assistant.get("model")?.as_str() != Some(model)
        || assistant.get("timestamp")?.as_f64() != Some(reset.timestamp)
    {
        return None;
    }
    let cause = assistant.get("errorCause")?;
    if cause.get("type")?.as_str() != Some("usage_limit")
        || cause.get("scope")?.as_str() != Some("model")
    {
        return None;
    }
    // Leave existing resets, account advice and out-of-credit instructions exactly as projected.
    let error_message = assistant.get("errorMessage")?.as_str()?;
    (error_message == format!("{provider}/{model} hit its usage limit"))
        .then(|| format!("{error_message} (resets {})", reset.clock))
}

/// Classify a terminal `agent_end` event. `baseline` is the assistant text observed before the
/// turn began; `observed_text` is the latest text seen during it.
pub fn agent_end_outcome(
    event: &Value,
    baseline: Option<&str>,
    observed_text: Option<&str>,
    reset: Option<&TurnLimitReset>,
) -> RunnerOutcome {
    let assistant = event
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| messages.iter().rev().find(|message| is_assistant(message)));
    let stop_reason = assistant.and_then(|message| message.get("stopReason")?.as_str());
    let error_message = assistant.and_then(|message| message.get("errorMessage")?.as_str());
    let aborted = event.get("aborted").and_then(Value::as_bool) == Some(true);
    if aborted || matches!(stop_reason, Some("error" | "aborted")) {
        let with_reset = (!aborted && stop_reason == Some("error"))
            .then(|| model_limit_message(assistant?, reset?))
            .flatten();
        let message = with_reset.or_else(|| error_message.map(str::to_string));
        let message = message.unwrap_or_else(|| {
            let reason = stop_reason.unwrap_or("aborted");
            format!("RPC child turn ended with stopReason \"{reason}\"")
        });
        return RunnerOutcome::error(RunnerFailureKind::ChildTurnFailed, message);
    }
    let message_text = assistant.and_then(extract_assistant_text);
    let final_text = message_text.or_else(|| {
        (observed_text != baseline)
            .then(|| observed_text.map(str::to_string))
            .flatten()
    });
    match final_text {
        Some(text) if !text.is_empty() => RunnerOutcome::completed(text),
        _ => RunnerOutcome::error(
            RunnerFailureKind::ChildTurnFailed,
            error_message.unwrap_or("RPC child turn produced no assistant output"),
        ),
    }
}

/// The turn outcome when the child process ends before a terminal `agent_end`.
pub fn exit_turn_outcome(exit: &ChildExitOutcome, final_text: Option<&str>) -> RunnerOutcome {
    if let ChildExitOutcome::Clean { facts } = exit {
        return match final_text {
            Some(text) if !text.is_empty() => RunnerOutcome::completed(text),
            _ => {
                let mut failure = RunnerFailure::new(
                    RunnerFailureKind::ChildTurnFailed,
                    "RPC child exited without assistant output",
                );
                if facts.pid.is_some() {
                    failure = failure.with_exit(RunnerExit {
                        kind: "clean",
                        code: facts.code,
                        signal: facts.signal.clone(),
                    });
                }
                RunnerOutcome::Error {
                    failure,
                    killed: false,
                }
            }
        };
    }
    let facts = map_exit_outcome_to_error(exit, false);
    let runner_exit = match exit {
        ChildExitOutcome::Killed { facts } => facts.pid.map(|_| RunnerExit {
            kind: "killed",
            code: facts.code,
            signal: facts.signal.clone(),
        }),
        ChildExitOutcome::Crashed { facts } => facts.pid.map(|_| RunnerExit {
            kind: "crashed",
            code: facts.code,
            signal: facts.signal.clone(),
        }),
        ChildExitOutcome::Clean { .. } | ChildExitOutcome::SpawnError { .. } => None,
    };
    let mut failure = RunnerFailure::new(
        RunnerFailureKind::ChildPromptFailed,
        facts
            .as_ref()
            .map_or("RPC child terminated abnormally", |facts| {
                facts.error_message.as_str()
            }),
    );
    if let Some(exit) = runner_exit {
        failure = failure.with_exit(exit);
    }
    RunnerOutcome::Error {
        failure,
        killed: facts.is_some_and(|facts| facts.killed),
    }
}

/// Concatenated `text` parts of an assistant message; `None` when there are none.
pub fn extract_assistant_text(message: &Value) -> Option<String> {
    if !is_assistant(message) {
        return None;
    }
    let text: String = message
        .get("content")?
        .as_array()?
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|part| part.get("text")?.as_str())
        .collect();
    (!text.is_empty()).then_some(text)
}

fn is_assistant(value: &Value) -> bool {
    value.get("role").and_then(Value::as_str) == Some("assistant")
}
