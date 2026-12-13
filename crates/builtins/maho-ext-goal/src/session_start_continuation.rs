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
