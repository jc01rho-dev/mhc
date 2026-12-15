//! Reads the goal continuations queued since the most recent real user message, distinguishing the
//! unattended loop a load-time flood guard must bound from limit-refused wakes that ran no model turn
//! (port of senpi goal/session-start-continuation.ts, senpi#4085).

/// The trailing goal continuations on a branch: those whose turn ran (`counted`, the loop the
/// load-time flood guard bounds) and whether the newest one was refused for a usage or rate limit
/// (the goal was waiting that limit out).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrailingGoalContinuations {
    /// Continuations whose turn ran: the unattended loop the load-time flood guard bounds.
    pub counted: u64,
    /// The newest continuation was refused for a usage or rate limit, so the goal was waiting that limit out.
    pub waiting_out_limit: bool,
}

/// Reads the goal continuations queued since the most recent real user message in the branch. A real
/// user message is the only reset: the assistant turns in between are exactly the unattended loop the
/// load-time admission guard exists to stop.
///
/// A continuation the provider refused for a usage or rate limit ran no model turn, so it is not part
/// of that loop (senpi#4085). A goal that waited a limit out for more wakes than the cap is therefore
/// not a flood, and it resumes after a restart or a config reload.
pub fn read_trailing_goal_continuations(
    entries: &[maho_ext_api::SessionEntry],
) -> TrailingGoalContinuations {
    let mut counted = 0;
    let mut waiting_out_limit: Option<bool> = None;
    let mut turn: Vec<maho_ai::types::AssistantMessage> = Vec::new();
    for entry in entries.iter().rev() {
        if entry.kind == "message" {
            match entry
                .data
                .get("message")
                .and_then(|message| message.get("role"))
            {
                Some(serde_json::Value::String(role)) if role == "user" => break,
                Some(serde_json::Value::String(role)) if role == "assistant" => {
                    if let Some(message) = entry
                        .data
                        .get("message")
                        .and_then(|message| serde_json::from_value(message.clone()).ok())
                    {
                        turn.push(message);
                    }
                }
                _ => {}
            }
            continue;
        }
        if entry.kind != "custom_message"
            || entry
                .data
                .get("customType")
                .and_then(serde_json::Value::as_str)
                != Some(crate::lifecycle_helpers::GOAL_CONTINUATION_MESSAGE_TYPE)
        {
            continue;
        }
        let refused = was_refused_for_limit(&turn);
        waiting_out_limit.get_or_insert(refused);
        if !refused {
            counted += 1;
        }
        turn.clear();
    }
    TrailingGoalContinuations {
        counted,
        waiting_out_limit: waiting_out_limit.unwrap_or(false),
    }
}

/// A run that ended on a provider error: the newest failed answer, and how many runs in a row before it did too
/// (senpi#7449).
#[derive(Clone, Debug, PartialEq)]
pub struct TrailingProviderFailure {
    /// The newest answer in the branch, which ended on a provider error.
    pub failure: maho_ai::types::AssistantMessage,
    /// Runs in a row that ended on a provider error, newest included: the retry attempt the backoff reached.
    pub attempts: u32,
}

/// Reads whether the branch's newest run ended on a provider error (senpi#7449), and how many runs before it did too,
/// back to the last real user message or the last run that ended otherwise. A run is bounded by goal continuations.
pub fn read_trailing_provider_failure(
    entries: &[maho_ext_api::SessionEntry],
) -> Option<TrailingProviderFailure> {
    let mut failure: Option<maho_ai::types::AssistantMessage> = None;
    let mut attempts = 0u32;
    let mut newest_of_run: Option<maho_ai::types::AssistantMessage> = None;
    // Whether the current run has had its first (newest, scanning backwards) assistant message examined.
    // Without this, a message that fails to parse leaves `newest_of_run` empty and an older assistant
    // in the same run gets adopted as the run's answer (senpi#7449 review F12).
    let mut saw_assistant = false;
    // One step past the oldest entry, like senpi's `index >= -1` loop: a branch that opens on a failed answer still
    // counts that run.
    let mut index = entries.len() as i64 - 1;
    while index >= -1 {
        let Some(entry) = usize::try_from(index).ok().map(|index| &entries[index]) else {
            // The sentinel: no entry before the oldest one, so the walk ends after this step.
            if let Some(newest) = newest_of_run
                && newest.stop_reason == maho_ai::types::StopReason::Error
            {
                failure.get_or_insert(newest);
                attempts = attempts.saturating_add(1);
            }
            break;
        };
        let role = entry
            .data
            .get("message")
            .and_then(|message| message.get("role"))
            .and_then(serde_json::Value::as_str);
        if entry.kind == "message" && role == Some("assistant") {
            if !saw_assistant {
                saw_assistant = true;
                newest_of_run = entry
                    .data
                    .get("message")
                    .and_then(|message| serde_json::from_value(message.clone()).ok());
            }
            index -= 1;
            continue;
        }
        let user_message = entry.kind == "message" && role == Some("user");
        let continuation = entry.kind == "custom_message"
            && entry
                .data
                .get("customType")
                .and_then(serde_json::Value::as_str)
                == Some(crate::lifecycle_helpers::GOAL_CONTINUATION_MESSAGE_TYPE);
        if !user_message && !continuation {
            index -= 1;
            continue;
        }
        // A run that produced an answer, or none at all, ends the walk: the failures before it are older runs.
        let Some(newest) = newest_of_run.take() else {
            break;
        };
        saw_assistant = false;
        if newest.stop_reason != maho_ai::types::StopReason::Error {
            break;
        }
        failure.get_or_insert(newest);
        attempts = attempts.saturating_add(1);
        if !continuation {
            break;
        }
        saw_assistant = false;
        index -= 1;
    }
    failure.map(|failure| TrailingProviderFailure { failure, attempts })
}
fn was_refused_for_limit(turn: &[maho_ai::types::AssistantMessage]) -> bool {
    // The branch is scanned backwards: the first error here ended the fallback ladder.
    let Some(last_answer) = turn.first() else {
        return false;
    };
    turn.iter()
        .all(|message| message.stop_reason == maho_ai::types::StopReason::Error)
        && crate::provider_retry::is_limit_refusal(&[maho_agent::types::AgentMessage::Llm(
            maho_ai::types::Message::Assistant(std::sync::Arc::new(last_answer.clone())),
        )])
}

#[cfg(test)]
#[path = "session_start_continuation_tests.rs"]
mod tests;
