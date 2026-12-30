use std::future::Future;

use serde_json::Value;

use crate::speculative::SpeculativeCompactionResult;
pub const POST_COMPACTION_MONITOR_COUNT: u32 = 5;
pub const POST_COMPACTION_NO_TEXT_THRESHOLD: u64 = 3;
pub const MAX_RECOVERY_ATTEMPTS: u32 = 3;
pub const RECOVERY_INSTRUCTIONS: &str =
    "RECOVERY: prior compaction caused degraded responses; rebuild context";
pub const RECOVERY_NOTIFICATION: &str =
    "Detected repeated no-text assistant responses; retried compaction recovery.";
/// Said when the recovery compaction could not run at all, instead of the retry line.
pub const RECOVERY_UNAVAILABLE_NOTIFICATION: &str = "Compaction unavailable after three empty replies. Check the tool results before trying /compact or switching models.";
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DegradationMonitorState {
    pub post_compaction_turns_remaining: u32,
    pub no_text_counter: u64,
    pub recovery_triggered_this_cycle: bool,
    pub recovery_attempts: u32,
}
pub struct MonitoredMessageContentPart<'a> {
    pub kind: &'a str,
    pub text: Option<&'a str>,
}
pub struct MonitoredMessageEvent<'a> {
    pub role: &'a str,
    /// The assistant message's stop reason; errors, truncation, cancellation and native tool
    /// turns have their own recovery owners and must not count as an empty reply. A tool call part
    /// is progress of its own, whatever the stop reason says.
    pub stop_reason: Option<&'a str>,
    pub content: &'a [MonitoredMessageContentPart<'a>],
}
pub struct RecoveryResult {
    pub applied: bool,
    pub reason: String,
}
pub fn create_degradation_monitor_state() -> DegradationMonitorState {
    DegradationMonitorState::default()
}
/// The monitor's view of the extension's message event: the text parts the caller collected,
/// with the role and stop reason read from the message JSON itself.
pub fn monitored_message_event<'a>(
    raw: &'a Value,
    content: &'a [MonitoredMessageContentPart<'a>],
) -> MonitoredMessageEvent<'a> {
    MonitoredMessageEvent {
        role: raw["role"].as_str().unwrap_or_default(),
        stop_reason: raw["stopReason"].as_str(),
        content,
    }
}
/// Why the recovery compaction ended, as [`recovery_notification`] reads it.
pub fn recovery_result(result: SpeculativeCompactionResult) -> RecoveryResult {
    RecoveryResult {
        applied: result == SpeculativeCompactionResult::Applied,
        reason: match result {
            SpeculativeCompactionResult::Applied => "applied",
            SpeculativeCompactionResult::Unavailable => "unavailable",
            SpeculativeCompactionResult::Failed => "failed",
            SpeculativeCompactionResult::Rejected | SpeculativeCompactionResult::Stale => {
                "rejected"
            }
        }
        .into(),
    }
}
pub fn reset_on_session_compact(state: &mut DegradationMonitorState) {
    state.post_compaction_turns_remaining = POST_COMPACTION_MONITOR_COUNT;
    state.no_text_counter = 0;
    state.recovery_triggered_this_cycle = false;
}
/// Decides whether this message triggers recovery; mutates counters only. Callers must drop any
/// lock on `state` before running the recovery compaction, whose `session_compact` re-enters the monitor.
pub fn begin_recovery(
    state: &mut DegradationMonitorState,
    event: &MonitoredMessageEvent<'_>,
) -> bool {
    if state.post_compaction_turns_remaining == 0 {
        return false;
    }
    let has_text = event.role != "assistant"
        || event.stop_reason.is_some_and(|reason| reason != "stop")
        || event.content.iter().any(|part| {
            part.kind == "toolCall"
                || (part.kind == "text" && part.text.is_some_and(|text| !text.is_empty()))
        });
    if has_text {
        state.no_text_counter = 0;
        return false;
    }
    state.no_text_counter = state.no_text_counter.saturating_add(1);
    if state.no_text_counter < POST_COMPACTION_NO_TEXT_THRESHOLD
        || state.recovery_triggered_this_cycle
        || state.recovery_attempts >= MAX_RECOVERY_ATTEMPTS
    {
        return false;
    }
    state.recovery_triggered_this_cycle = true;
    state.recovery_attempts = state.recovery_attempts.saturating_add(1);
    state.no_text_counter = 0;
    true
}
/// What the recovery attempt is worth saying: the retry line when it applied, the unavailable
/// line when compaction could not run at all, and nothing for a failure that already said its own.
pub fn recovery_notification(result: &RecoveryResult) -> Option<&'static str> {
    if result.applied {
        Some(RECOVERY_NOTIFICATION)
    } else if result.reason == "unavailable" {
        Some(RECOVERY_UNAVAILABLE_NOTIFICATION)
    } else {
        None
    }
}
pub async fn handle_message_end<F, Fut, N>(
    state: &mut DegradationMonitorState,
    event: MonitoredMessageEvent<'_>,
    apply_compaction: F,
    notify: N,
) where
    F: FnOnce(&'static str) -> Fut,
    Fut: Future<Output = RecoveryResult>,
    N: FnOnce(&'static str),
{
    if !begin_recovery(state, &event) {
        return;
    }
    let result = apply_compaction(RECOVERY_INSTRUCTIONS).await;
    if let Some(line) = recovery_notification(&result) {
        notify(line);
    }
}
pub fn handle_turn_end(state: &mut DegradationMonitorState) {
    state.post_compaction_turns_remaining = state.post_compaction_turns_remaining.saturating_sub(1);
}
