//! Pure continuation admission and progress fingerprints from goal/continuation.ts.
use crate::types::{Goal, GoalStatus};
pub const GOAL_CONTINUATION_CAP: u64 = 8;
pub const GOAL_STALL_TOOLLESS_THRESHOLD: u64 = 3;
pub const GOAL_REPETITION_HASH_STREAK: usize = 3;
/// Unattended replies in a row that change nothing, whatever their wording, before the goal stops (#5160).
/// Measured tool-less stretches that later recovered into tool use were p99 7 (omo#10280), so 8 sits just above
/// them and still leaves the stall check (at 3) several answers.
pub const GOAL_IDLE_REPLY_STREAK: u64 = 8;
/// Monitor-delayed wakes in a row that fired only because a question to the user was still pending, before
/// the goal pauses instead of waking again (#5160). Each wake waits out the question's idle window
/// (`askUser.timeoutMinutes`), so without a bound an unanswered question re-prompted the model every window
/// all night.
pub const GOAL_ASK_USER_WAIT_WAKE_LIMIT: u64 = 2;
pub const GOAL_LENGTH_RECOVERY_LIMIT: u64 = 1;
/// Consecutive automatic continuations without progress before the goal blocks (omo#10280).
/// Progress is a new tool effect, a changed todo state, or new human input (direct, or a
/// human-input monitor delivery); varied narration alone is not.
pub const GOAL_NO_PROGRESS_CONTINUATION_LIMIT: u64 = 60;
pub const GOAL_USER_GRACE_DELAY_MS: u64 = 10_000;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoalContinuationPath {
    Immediate,
    MonitorDelayed,
    UserGrace,
    SessionStart,
    SystemRecovery,
    ProviderRecovery,
}
pub use maho_ai::types::StopReason;
pub struct GoalContinuationInput<'a> {
    pub goal: Option<&'a Goal>,
    pub is_idle: bool,
    pub has_pending_messages: bool,
    pub path: GoalContinuationPath,
    pub last_stop_reason: Option<StopReason>,
    pub last_turn_was_malformed_tool_use: bool,
    pub consecutive_continuations: u64,
    pub last_continuation_signature: Option<&'a str>,
    pub current_signature: Option<&'a str>,
    /// The last turn's tools did something they had not done lately (`tool_effect_fingerprint`).
    pub new_tool_effect: bool,
    pub consecutive_length_recoveries: u64,
    pub recent_normalized_output_hashes: &'a [String],
    pub toolless_continuation_streak: u64,
    /// Unattended replies in a row that made no progress (#5160); see `is_idle_reply_loop`.
    pub idle_reply_streak: u64,
    /// Monitor-delayed wakes in a row whose only live wake source was a pending ask-user question (#5160).
    pub ask_user_wait_wakes: u64,
    pub continuation_pending: bool,
    pub last_turn_stuck_on_context_overflow: bool,
    /// The wake re-checks a provider that refused for a usage or rate limit, either on the armed
    /// provider retry or as the first wake of a session opened in the middle of that wait. Waiting
    /// out a limit is not a stall, so it spends neither the continuation cap nor the no-progress
    /// budget (senpi#4085). Only the ProviderRecovery and SessionStart verdict paths honor it.
    pub limit_wait: bool,
    /// A timed look at a wait with a live channel. Waiting is not a stall either: the looks may go on
    /// for days, and the delivery that ends the wait must still find the cap unspent (senpi#3877,
    /// senpi dbe3480ea).
    pub wait_look: bool,
}
impl GoalContinuationInput<'_> {
    /// A limit-wait re-check spends neither budget (senpi#4085); only the provider-recovery and
    /// session-start paths can be one, for the verdict and the recorded delivery alike.
    pub fn is_limit_wait(&self) -> bool {
        self.limit_wait
            && matches!(
                self.path,
                GoalContinuationPath::ProviderRecovery | GoalContinuationPath::SessionStart
            )
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DenyReason {
    NotEligible,
    SingleFlight,
    Cap,
    Stale,
    Repetition,
    Idle,
    AwaitingInput,
    LengthExhausted,
    NoProgress,
    ContextOverflow,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContinuationPrompt {
    Full,
    Minimal,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoalContinuationVerdict {
    Continue {
        prompt: ContinuationPrompt,
        stall_notice: bool,
    },
    Deny(DenyReason),
}
pub fn should_queue_goal_continuation_when_idle(
    goal: Option<&Goal>,
    is_idle: bool,
    has_pending_messages: bool,
) -> bool {
    goal.is_some_and(|g| g.status == GoalStatus::Active) && is_idle && !has_pending_messages
}
pub fn is_malformed_tool_use_turn(message: &maho_ai::types::AssistantMessage) -> bool {
    if message
        .content
        .iter()
        .any(|content| matches!(content, maho_ai::types::ContentBlock::ToolCall(_)))
    {
        return false;
    }
    message.stop_reason == StopReason::ToolUse
        || message.stop_reason == StopReason::Stop
            && message.diagnostics.as_ref().is_some_and(|diagnostics| {
                diagnostics
                    .iter()
                    .any(|d| d.kind == maho_agent::EMPTY_TOOL_USE_DEMOTION_DIAGNOSTIC)
            })
}
/// `MONITOR_NOTIFICATION_CUSTOM_TYPE` in builtin/monitor-state-event.ts.
pub const MONITOR_NOTIFICATION_CUSTOM_TYPE: &str = "senpi-monitor:notification";
/// `isHumanInputMonitorNotification`: a delivered monitor notification carrying a person's words.
pub fn is_human_input_monitor_notification(message: &maho_agent::types::AgentMessage) -> bool {
    let maho_agent::types::AgentMessage::Custom(maho_agent::types::CustomAgentMessage::Custom(
        custom,
    )) = message
    else {
        return false;
    };
    custom.custom_type == MONITOR_NOTIFICATION_CUSTOM_TYPE
        && custom
            .details
            .as_ref()
            .and_then(|details| details.get("monitors"))
            .and_then(serde_json::Value::as_array)
            .is_some_and(|monitors| {
                monitors.iter().any(|monitor| {
                    monitor.get("humanInput") == Some(&serde_json::Value::Bool(true))
                })
            })
}
pub fn continuation_turn_used_tools(messages: &[maho_agent::types::AgentMessage]) -> bool {
    messages.iter().any(|message| {
        message.as_tool_result().is_some()
            || message.as_assistant().is_some_and(|a| {
                a.content
                    .iter()
                    .any(|c| matches!(c, maho_ai::types::ContentBlock::ToolCall(_)))
            })
    })
}
pub fn should_queue_goal_continuation_after_agent_end(
    goal: Option<&Goal>,
    has_pending_messages: bool,
    messages: &[maho_agent::types::AgentMessage],
) -> bool {
    if !goal.is_some_and(|g| g.status == GoalStatus::Active) || has_pending_messages {
        return false;
    }
    did_agent_end_cleanly(messages)
}
pub fn did_agent_end_cleanly(messages: &[maho_agent::types::AgentMessage]) -> bool {
    let Some((index, assistant)) = messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, m)| m.as_assistant().map(|a| (i, a)))
    else {
        return false;
    };
    if !matches!(assistant.stop_reason, StopReason::Stop | StopReason::Length)
        && !is_malformed_tool_use_turn(assistant)
    {
        return false;
    }
    static ABORTED: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let aborted =
        ABORTED.get_or_init(
            || match regex::Regex::new(r"(?i)(?-u:\b)abort(?:ed)?(?-u:\b)") {
                Ok(regex) => regex,
                Err(error) => panic!("invalid static abort expression: {error}"),
            },
        );
    !messages[index + 1..].iter().filter_map(maho_agent::types::AgentMessage::as_tool_result).any(|result| result.is_error && result.content.iter().any(|content| matches!(content, maho_ai::types::ContentBlock::Text(text) if aborted.is_match(&text.text))))
}
/// True when the persisted continuation stop specifically paused an unanswered question (#5160).
pub fn is_awaiting_input_stop(goal: &Goal) -> bool {
    goal.continuation_stopped_at.is_some()
        && goal
            .continuation_stopped_detail
            .as_ref()
            .is_some_and(|detail| detail.reason == "awaiting-input")
}
pub fn evaluate_goal_continuation(input: &GoalContinuationInput<'_>) -> GoalContinuationVerdict {
    use GoalContinuationVerdict::Deny;
    // A reloaded monitor starts with fresh counters. The saved stop lasts until input or an explicit resume (#5160).
    if input.goal.is_some_and(is_awaiting_input_stop) {
        return Deny(DenyReason::NotEligible);
    }
    let active = input.goal.is_some_and(|g| g.status == GoalStatus::Active);
    if active && input.last_turn_stuck_on_context_overflow {
        return Deny(DenyReason::ContextOverflow);
    }
    let path_eligible = match input.path {
        GoalContinuationPath::SystemRecovery | GoalContinuationPath::ProviderRecovery => true,
        GoalContinuationPath::Immediate => {
            input.last_turn_was_malformed_tool_use
                || matches!(
                    input.last_stop_reason,
                    Some(StopReason::Stop | StopReason::Length)
                )
        }
        GoalContinuationPath::MonitorDelayed
        | GoalContinuationPath::UserGrace
        | GoalContinuationPath::SessionStart => input.is_idle,
    };
    if !active || input.has_pending_messages || !path_eligible {
        return Deny(DenyReason::NotEligible);
    }
    if input.continuation_pending {
        return Deny(DenyReason::SingleFlight);
    }
    if let Some(latest) = input.recent_normalized_output_hashes.last()
        && input
            .recent_normalized_output_hashes
            .iter()
            .rev()
            .take_while(|h| *h == latest)
            .count()
            >= GOAL_REPETITION_HASH_STREAK
    {
        return Deny(DenyReason::Repetition);
    }
    if is_idle_reply_loop(input) {
        return Deny(DenyReason::Idle);
    }
    if is_unanswered_question_wait(input) {
        return Deny(DenyReason::AwaitingInput);
    }
    let waits = input.is_limit_wait() || input.wait_look;
    // Monitor-delayed deliveries are exempt: armed-wake waiting is rate-limited by the cache-aware timer.
    if !waits
        && input.path != GoalContinuationPath::MonitorDelayed
        && input
            .goal
            .and_then(|g| g.no_progress_continuations)
            .unwrap_or(0)
            >= GOAL_NO_PROGRESS_CONTINUATION_LIMIT
    {
        return Deny(DenyReason::NoProgress);
    }
    if !waits && input.consecutive_continuations >= GOAL_CONTINUATION_CAP {
        return Deny(DenyReason::Cap);
    }
    if matches!(
        input.path,
        GoalContinuationPath::Immediate | GoalContinuationPath::UserGrace
    ) &&
        // The signature holds the todo counts and the closing text only. A first tool turn can repeat both (#10156); later
        // ones clear the signature as progress before it is compared.
        !input.new_tool_effect
        && input.last_continuation_signature.is_some()
        && input.last_continuation_signature == input.current_signature
    {
        return Deny(DenyReason::Stale);
    }
    let prompt = if input.last_stop_reason == Some(StopReason::Length) {
        if input.consecutive_length_recoveries >= GOAL_LENGTH_RECOVERY_LIMIT {
            return Deny(DenyReason::LengthExhausted);
        }
        ContinuationPrompt::Minimal
    } else {
        ContinuationPrompt::Full
    };
    GoalContinuationVerdict::Continue {
        prompt,
        stall_notice: input.toolless_continuation_streak >= GOAL_STALL_TOOLLESS_THRESHOLD,
    }
}
/// Reworded "still waiting" replies hash differently, so the exact-hash streak never forms; a run of replies
/// that make no progress is the same loop. Progress is the no-progress guard's definition (a new tool effect,
/// a todo change, human input), so a re-check that repeats an earlier effect does not break the run. Only
/// unattended paths: monitor-delayed waits are paced by their backstop timer (senpi#5160).
fn is_idle_reply_loop(input: &GoalContinuationInput<'_>) -> bool {
    if !matches!(
        input.path,
        GoalContinuationPath::Immediate | GoalContinuationPath::UserGrace
    ) {
        return false;
    }
    input.idle_reply_streak >= GOAL_IDLE_REPLY_STREAK
}

/// Only the person can answer a pending question: past the wake limit, waking the model again cannot move the
/// goal (#5160).
fn is_unanswered_question_wait(input: &GoalContinuationInput<'_>) -> bool {
    input.path == GoalContinuationPath::MonitorDelayed
        && input.ask_user_wait_wakes > GOAL_ASK_USER_WAIT_WAKE_LIMIT
}

/// The watches whose end or pause these messages tell the model about: their summary, not a plain line
/// (senpi dbe3480ea).
pub fn paused_monitors_told_in(messages: &[maho_agent::types::AgentMessage]) -> Vec<String> {
    messages
        .iter()
        .filter(|message| is_monitor_notification(message))
        .flat_map(|message| {
            let maho_agent::types::AgentMessage::Custom(
                maho_agent::types::CustomAgentMessage::Custom(custom),
            ) = message
            else {
                return Vec::new();
            };
            custom
                .details
                .as_ref()
                .and_then(|details| details.get("monitors"))
                .and_then(serde_json::Value::as_array)
                .map_or_else(Vec::new, |monitors| {
                    monitors
                        .iter()
                        .filter(|monitor| {
                            monitor
                                .get("kinds")
                                .and_then(serde_json::Value::as_array)
                                .is_some_and(|kinds| {
                                    kinds.iter().any(|kind| kind.as_str() == Some("summary"))
                                })
                        })
                        .filter_map(|monitor| {
                            monitor
                                .get("id")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                        })
                        .collect()
                })
        })
        .collect()
}

/// The calls of a turn in which something succeeded, numbers masked as in `tool_effect_fingerprint`;
/// results are left out. Reading the same thing again is not work, whatever it answers.
pub fn tool_call_signatures(messages: &[maho_agent::types::AgentMessage]) -> Vec<String> {
    use maho_ai::types::ContentBlock;
    if tool_effect_fingerprint(messages).is_none() {
        return Vec::new();
    }
    messages
        .iter()
        .filter_map(|message| message.as_assistant())
        .flat_map(|assistant| {
            assistant
                .content
                .iter()
                .filter_map(|content| match content {
                    ContentBlock::ToolCall(call) => Some(format!(
                        "{}:{}",
                        call.name,
                        call_arguments(&call.name, &call.arguments)
                    )),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Whether a message is a monitor notification (any source).
pub fn is_monitor_notification(message: &maho_agent::types::AgentMessage) -> bool {
    let maho_agent::types::AgentMessage::Custom(maho_agent::types::CustomAgentMessage::Custom(
        custom,
    )) = message
    else {
        return false;
    };
    custom.custom_type == MONITOR_NOTIFICATION_CUSTOM_TYPE
}

pub fn normalize_assistant_text(text: &str) -> String {
    text.to_lowercase()
        .split(crate::validation::js_whitespace)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}
pub fn hash_assistant_text(text: &str) -> String {
    let hash = normalize_assistant_text(text)
        .encode_utf16()
        .fold(0x811c9dc5_u32, |hash, unit| {
            (hash ^ u32::from(unit)).wrapping_mul(0x01000193)
        });
    format!("{hash:08x}")
}
pub fn build_goal_continuation_signature(
    goal: &Goal,
    open_todos: usize,
    total_todos: usize,
    last_assistant_text_hash: &str,
) -> String {
    format!(
        "{}:{open_todos}/{total_todos}:{last_assistant_text_hash}",
        goal.id
    )
}
pub fn has_goal_continuation_progress(input: &GoalContinuationInput<'_>) -> bool {
    input.last_continuation_signature.is_some()
        && input.current_signature.is_some()
        && input.last_continuation_signature != input.current_signature
}
/// True when the open/total todo counts in the signature changed; the narration hash is ignored.
pub fn has_goal_todo_progress(
    last_continuation_signature: Option<&str>,
    current_signature: Option<&str>,
) -> bool {
    let (Some(last), Some(current)) = (last_continuation_signature, current_signature) else {
        return false;
    };
    todo_state_of_signature(last) != todo_state_of_signature(current)
}
fn todo_state_of_signature(signature: &str) -> &str {
    signature
        .rfind(':')
        .map_or(signature, |index| &signature[..index])
}
/// How many recent tool-effect fingerprints a new one must differ from to count as progress. Far
/// above the guard's 60, so rotating through a fixed set of calls earns at most one progress turn
/// per distinct call.
pub const GOAL_TOOL_EFFECT_WINDOW: usize = 256;
// The tool kind decides, not the shape of the arguments: for these tools the arguments are the
// change itself, so masking their numbers would merge distinct edits into one fingerprint.
const MUTATING_TOOL_NAMES: [&str; 4] = ["edit", "write", "apply_patch", "todo"];
fn static_regex(
    cell: &'static std::sync::OnceLock<regex::Regex>,
    pattern: &str,
) -> &'static regex::Regex {
    cell.get_or_init(|| match regex::Regex::new(pattern) {
        Ok(regex) => regex,
        Err(error) => panic!("invalid static tool-effect expression: {error}"),
    })
}
/// Candidate run-to-run noise in a result: ISO timestamps, clock times, durations with the unit
/// attached, pids, numbers of ten or more digits, and hex ids that mix digits with a-f letters.
/// Small counters ("12/200 modules"), file positions ("parser.ts:12:30") and spaced counts
/// ("3 m remaining") stay visible because [`mask_volatile_result_noise`] checks the context the
/// regex crate cannot express. `\b` and digits are ASCII as in the JavaScript source.
fn volatile_result_token() -> &'static regex::Regex {
    static CELL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static_regex(
        &CELL,
        r"(?i)([0-9]{4}-[0-9]{2}-[0-9]{2}[T ][0-9]{2}:[0-9]{2}(?::[0-9]{2})?(?:\.[0-9]+)?Z?)|([0-9]{1,2}:[0-9]{2}(?::[0-9]{2})?(?:\.[0-9]+)?)|(?-u:\b)[0-9]+(?:\.[0-9]+)?(?:ns|µs|us|ms|s|m|h)(?-u:\b)|(?-u:\b)pid[ =:]?[0-9]+|(?-u:\b)[0-9]{10,}(?-u:\b)|((?-u:\b)[0-9a-f]{8,}(?-u:\b))",
    )
}
/// Masks the noise [`volatile_result_token`] finds. Two of the alternatives need a guard the regex
/// crate has no look-around for: a clock time is noise only when it stands alone, and a hex id
/// only when it mixes digits with a-f letters.
fn mask_volatile_result_noise(text: &str) -> String {
    volatile_result_token()
        .replace_all(text, |captures: &regex::Captures<'_>| {
            let Some(token) = captures.get(0) else {
                return "#".to_owned();
            };
            if captures.get(2).is_some() && !stands_alone(text, &token) {
                return token.as_str().to_owned();
            }
            if captures.get(3).is_some() && !mixes_digits_and_hex_letters(token.as_str()) {
                return token.as_str().to_owned();
            }
            "#".to_owned()
        })
        .into_owned()
}
/// A clock time stands alone when no word character, `:` or `.` precedes it and no word character
/// or `:` follows it, so `parser.ts:12:30` keeps its line and column while `at 12:30` is masked.
fn stands_alone(text: &str, token: &regex::Match<'_>) -> bool {
    let before = text[..token.start()].chars().next_back();
    let after = text[token.end()..].chars().next();
    !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':' || c == '.')
        && !after.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
}
/// The candidate token is `[0-9a-f]{8,}`, so any byte that is not a digit is a letter.
fn mixes_digits_and_hex_letters(token: &str) -> bool {
    token.bytes().any(|byte| byte.is_ascii_digit())
        && token.bytes().any(|byte| !byte.is_ascii_digit())
}
/// Any number or long hex id in a non-mutating call's arguments.
fn volatile_argument_token() -> &'static regex::Regex {
    static CELL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static_regex(&CELL, r"(?i)(?-u:\b)[0-9a-f]{8,}(?-u:\b)|[0-9]+")
}
fn call_arguments(name: &str, arguments: &serde_json::Map<String, serde_json::Value>) -> String {
    let json = serde_json::to_string(arguments).unwrap_or_default();
    if MUTATING_TOOL_NAMES.contains(&name) {
        json
    } else {
        volatile_argument_token()
            .replace_all(&json, "#")
            .into_owned()
    }
}
/// Fingerprint of what a turn's tools did: every call's name and arguments (numbers masked unless
/// the tool mutates files), and every result's error flag and text with run-to-run noise masked.
/// A turn whose tool results all failed has no fingerprint: failing is never progress.
pub fn tool_effect_fingerprint(messages: &[maho_agent::types::AgentMessage]) -> Option<String> {
    use maho_ai::types::ContentBlock;
    let mut parts = Vec::new();
    let mut succeeded = false;
    for message in messages {
        if let Some(assistant) = message.as_assistant() {
            for content in &assistant.content {
                if let ContentBlock::ToolCall(call) = content {
                    parts.push(format!(
                        "call:{}:{}",
                        call.name,
                        call_arguments(&call.name, &call.arguments)
                    ));
                }
            }
        } else if let Some(result) = message.as_tool_result() {
            let text = result
                .content
                .iter()
                .map(|content| match content {
                    ContentBlock::Text(text) => text.text.as_str(),
                    other => other.type_name(),
                })
                .collect::<Vec<_>>()
                .join("\n");
            succeeded |= !result.is_error;
            parts.push(format!(
                "result:{}:{}:{}",
                result.tool_name,
                if result.is_error { "error" } else { "ok" },
                mask_volatile_result_noise(&text)
            ));
        }
    }
    succeeded.then(|| hash_assistant_text(&parts.join("\u{0}")))
}
#[cfg(test)]
mod tests {
    use super::*;
    fn goal() -> Goal {
        Goal {
            id: "g".into(),
            thread_id: "t".into(),
            objective: "work".into(),
            status: GoalStatus::Active,
            token_budget: None,
            tokens_used: 0,
            time_used_seconds: 0.0,
            consecutive_continuations: None,
            unattended_continuations: None,
            no_progress_continuations: None,
            last_continuation_signature: None,
            continuation_stopped_at: None,
            continuation_stopped_detail: None,
            created_at: 1,
            updated_at: 1,
            last_started_at: None,
            blocked_reason: None,
            blocked_at: None,
            completed_at: None,
        }
    }
    fn input(goal: &Goal) -> GoalContinuationInput<'_> {
        GoalContinuationInput {
            goal: Some(goal),
            is_idle: true,
            has_pending_messages: false,
            path: GoalContinuationPath::Immediate,
            last_stop_reason: Some(StopReason::Stop),
            last_turn_was_malformed_tool_use: false,
            consecutive_continuations: 0,
            last_continuation_signature: None,
            current_signature: None,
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
        }
    }
    /// The streak the delivery owner reads from the monitor is the one the idle-reply guard judges: eight replies in
    /// a row that made no progress end the run, and the count handed to the evaluation is the monitor's, not zero.
    #[test]
    fn the_monitors_idle_reply_streak_reaches_the_idle_guard() {
        let goal = goal();
        let mut monitor = crate::monitor_continuation::MonitorAwareGoalContinuation::default();
        for _ in 0..GOAL_IDLE_REPLY_STREAK {
            monitor.record_idle_reply(&[], false, false, false);
        }
        assert_eq!(monitor.idle_reply_streak(), GOAL_IDLE_REPLY_STREAK);
        let mut input = input(&goal);
        input.idle_reply_streak = monitor.idle_reply_streak();
        assert_eq!(
            evaluate_goal_continuation(&input),
            GoalContinuationVerdict::Deny(DenyReason::Idle)
        );
        input.idle_reply_streak = 0;
        assert_ne!(
            evaluate_goal_continuation(&input),
            GoalContinuationVerdict::Deny(DenyReason::Idle)
        );
    }
    /// senpi d43c3359ac (#5160): an awaiting-input stop stays ineligible on every path until the user resumes.
    #[test]
    fn keeps_an_awaiting_input_stop_ineligible_until_the_user_resumes() {
        let paused = Goal {
            continuation_stopped_at: Some(123),
            continuation_stopped_detail: Some(crate::types::GoalContinuationStoppedDetail {
                reason: "awaiting-input".into(),
                consecutive_continuations: 2,
                unattended_continuations: 0,
                no_progress_continuations: 0,
            }),
            ..goal()
        };
        for path in [
            GoalContinuationPath::Immediate,
            GoalContinuationPath::UserGrace,
            GoalContinuationPath::MonitorDelayed,
            GoalContinuationPath::SessionStart,
            GoalContinuationPath::ProviderRecovery,
            GoalContinuationPath::SystemRecovery,
        ] {
            let mut input = input(&paused);
            input.path = path;
            assert_eq!(
                evaluate_goal_continuation(&input),
                GoalContinuationVerdict::Deny(DenyReason::NotEligible),
                "{path:?}"
            );
        }
    }
    /// senpi a451f43b48 (#5160): a goal parked on a still-pending question gets two monitor-delayed wakes at
    /// the question's idle deadline, and the third pauses it instead of waking the model again; no other path
    /// is bounded by the wake count.
    #[test]
    fn an_unanswered_question_pauses_after_the_wake_limit_on_the_monitor_path_only() {
        let goal = goal();
        let mut input = input(&goal);
        input.path = GoalContinuationPath::MonitorDelayed;
        input.ask_user_wait_wakes = GOAL_ASK_USER_WAIT_WAKE_LIMIT;
        assert!(matches!(
            evaluate_goal_continuation(&input),
            GoalContinuationVerdict::Continue { .. }
        ));
        input.ask_user_wait_wakes += 1;
        assert_eq!(
            evaluate_goal_continuation(&input),
            GoalContinuationVerdict::Deny(DenyReason::AwaitingInput)
        );
        for path in [
            GoalContinuationPath::Immediate,
            GoalContinuationPath::UserGrace,
            GoalContinuationPath::SessionStart,
            GoalContinuationPath::SystemRecovery,
            GoalContinuationPath::ProviderRecovery,
        ] {
            input.path = path;
            assert_ne!(
                evaluate_goal_continuation(&input),
                GoalContinuationVerdict::Deny(DenyReason::AwaitingInput),
                "{path:?}"
            );
        }
    }
    #[test]
    fn persisted_cap_applies_to_every_path() {
        let goal = goal();
        for path in [
            GoalContinuationPath::Immediate,
            GoalContinuationPath::MonitorDelayed,
            GoalContinuationPath::UserGrace,
            GoalContinuationPath::SessionStart,
            GoalContinuationPath::SystemRecovery,
            GoalContinuationPath::ProviderRecovery,
        ] {
            let mut input = input(&goal);
            input.path = path;
            input.consecutive_continuations = 8;
            let result = evaluate_goal_continuation(&input);
            assert_eq!(result, GoalContinuationVerdict::Deny(DenyReason::Cap));
        }
    }
    /// senpi#4085: a limit-wait re-check on the provider-recovery or session-start path spends neither
    /// the continuation cap nor the no-progress budget, whatever the stored counters say; on any other
    /// path the flag is ignored.
    #[test]
    fn limit_wait_skips_cap_and_no_progress_only_on_recovery_paths() {
        let mut stored = goal();
        stored.no_progress_continuations = Some(GOAL_NO_PROGRESS_CONTINUATION_LIMIT);
        for path in [
            GoalContinuationPath::ProviderRecovery,
            GoalContinuationPath::SessionStart,
        ] {
            let mut input = input(&stored);
            input.path = path;
            input.consecutive_continuations = GOAL_CONTINUATION_CAP;
            input.limit_wait = true;
            assert!(
                matches!(
                    evaluate_goal_continuation(&input),
                    GoalContinuationVerdict::Continue { .. }
                ),
                "{path:?} limit wait must be admitted"
            );
            input.limit_wait = false;
            assert_eq!(
                evaluate_goal_continuation(&input),
                GoalContinuationVerdict::Deny(DenyReason::NoProgress)
            );
        }
        for path in [
            GoalContinuationPath::Immediate,
            GoalContinuationPath::MonitorDelayed,
            GoalContinuationPath::UserGrace,
            GoalContinuationPath::SystemRecovery,
        ] {
            let mut input = input(&stored);
            input.path = path;
            input.consecutive_continuations = GOAL_CONTINUATION_CAP;
            input.limit_wait = true;
            let denied = evaluate_goal_continuation(&input);
            assert!(
                matches!(denied, GoalContinuationVerdict::Deny(_)),
                "{path:?} must ignore limit_wait"
            );
        }
    }
    #[test]
    fn only_active_idle_goal_without_pending_messages_queues() {
        let goal = goal();
        let result = [
            should_queue_goal_continuation_when_idle(Some(&goal), true, false),
            should_queue_goal_continuation_when_idle(Some(&goal), false, false),
            should_queue_goal_continuation_when_idle(Some(&goal), true, true),
            should_queue_goal_continuation_when_idle(None, true, false),
        ];
        assert_eq!(result, [true, false, false, false]);
    }
    #[test]
    fn overflow_has_priority_over_other_denials() {
        let goal = goal();
        let mut input = input(&goal);
        input.last_turn_stuck_on_context_overflow = true;
        input.has_pending_messages = true;
        let result = evaluate_goal_continuation(&input);
        assert_eq!(
            result,
            GoalContinuationVerdict::Deny(DenyReason::ContextOverflow)
        );
    }
    #[test]
    fn repetition_precedes_cap() {
        let goal = goal();
        let hashes = vec!["same".into(); 3];
        let mut input = input(&goal);
        input.recent_normalized_output_hashes = &hashes;
        input.consecutive_continuations = 8;
        let result = evaluate_goal_continuation(&input);
        assert_eq!(
            result,
            GoalContinuationVerdict::Deny(DenyReason::Repetition)
        );
    }
    #[test]
    fn exempts_the_monitor_delayed_path_from_the_no_progress_limit() {
        let mut goal = goal();
        goal.no_progress_continuations = Some(GOAL_NO_PROGRESS_CONTINUATION_LIMIT);
        let mut input = input(&goal);
        input.path = GoalContinuationPath::MonitorDelayed;
        let result = evaluate_goal_continuation(&input);
        assert!(matches!(result, GoalContinuationVerdict::Continue { .. }));
    }
    #[test]
    fn length_recovery_is_minimal_once() {
        let goal = goal();
        let mut input = input(&goal);
        input.last_stop_reason = Some(StopReason::Length);
        let result = evaluate_goal_continuation(&input);
        assert_eq!(
            result,
            GoalContinuationVerdict::Continue {
                prompt: ContinuationPrompt::Minimal,
                stall_notice: false
            }
        );
    }
    #[test]
    fn repeated_length_recovery_is_denied() {
        let goal = goal();
        let mut input = input(&goal);
        input.last_stop_reason = Some(StopReason::Length);
        input.consecutive_length_recoveries = 1;
        let result = evaluate_goal_continuation(&input);
        assert_eq!(
            result,
            GoalContinuationVerdict::Deny(DenyReason::LengthExhausted)
        );
    }
    #[test]
    fn stale_immediate_signature_is_denied() {
        let goal = goal();
        let mut input = input(&goal);
        input.last_continuation_signature = Some("same");
        input.current_signature = Some("same");
        let result = evaluate_goal_continuation(&input);
        assert_eq!(result, GoalContinuationVerdict::Deny(DenyReason::Stale));
    }
    /// senpi ea2d418a8d (#10156): a first tool turn only seeds the progress guard, so the signature alone
    /// cannot call it stale on the paths that compare it.
    #[test]
    fn a_new_tool_effect_is_not_stale_on_immediate_or_user_grace() {
        let goal = goal();
        for path in [
            GoalContinuationPath::Immediate,
            GoalContinuationPath::UserGrace,
        ] {
            let mut input = input(&goal);
            input.path = path;
            input.last_continuation_signature = Some("goal-1:1/2:abc123");
            input.current_signature = Some("goal-1:1/2:abc123");
            input.new_tool_effect = true;
            assert!(
                matches!(
                    evaluate_goal_continuation(&input),
                    GoalContinuationVerdict::Continue { .. }
                ),
                "{path:?}"
            );
            input.new_tool_effect = false;
            assert_eq!(
                evaluate_goal_continuation(&input),
                GoalContinuationVerdict::Deny(DenyReason::Stale),
                "{path:?}"
            );
        }
    }
    #[test]
    fn normalized_hash_ignores_case_and_spacing() {
        let text = "  Work\n MORE  ";
        let result = hash_assistant_text(text);
        assert_eq!(result, hash_assistant_text("work more"));
    }
    #[test]
    fn single_flight_blocks_delivery() {
        let goal = goal();
        let mut input = input(&goal);
        input.continuation_pending = true;
        let result = evaluate_goal_continuation(&input);
        assert_eq!(
            result,
            GoalContinuationVerdict::Deny(DenyReason::SingleFlight)
        );
    }
    fn assistant(stop: StopReason) -> maho_ai::types::AssistantMessage {
        serde_json::from_value(serde_json::json!({"content":[],"api":"faux","provider":"faux","model":"faux","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"stopReason":stop,"timestamp":0})).unwrap()
    }
    #[test]
    fn clean_agent_end_queues_active_goal() {
        let goal = goal();
        let messages = vec![
            maho_ai::types::Message::Assistant(std::sync::Arc::new(assistant(StopReason::Stop)))
                .into(),
        ];
        let result = should_queue_goal_continuation_after_agent_end(Some(&goal), false, &messages);
        assert!(result);
    }
    #[test]
    fn terminal_error_agent_end_does_not_queue() {
        let goal = goal();
        let messages = vec![
            maho_ai::types::Message::Assistant(std::sync::Arc::new(assistant(StopReason::Error)))
                .into(),
        ];
        let result = should_queue_goal_continuation_after_agent_end(Some(&goal), false, &messages);
        assert!(!result);
    }
    #[test]
    fn raw_empty_tool_use_is_malformed() {
        let message = assistant(StopReason::ToolUse);
        let result = is_malformed_tool_use_turn(&message);
        assert!(result);
    }
    #[test]
    fn demotion_diagnostic_preserves_malformed_admission() {
        let mut message = assistant(StopReason::Stop);
        message.diagnostics = Some(vec![
            maho_ai::utils::diagnostics::AssistantMessageDiagnostic {
                kind: maho_agent::EMPTY_TOOL_USE_DEMOTION_DIAGNOSTIC.into(),
                timestamp: 0,
                error: None,
                details: None,
            },
        ]);
        let result = is_malformed_tool_use_turn(&message);
        assert!(result);
    }
    #[test]
    fn aborted_error_tool_result_prevents_continuation() {
        let goal = goal();
        let messages = vec![
            maho_ai::types::Message::Assistant(std::sync::Arc::new(assistant(StopReason::Stop)))
                .into(),
            maho_ai::types::Message::ToolResult(maho_ai::types::ToolResultMessage {
                tool_call_id: "call".into(),
                tool_name: "wait".into(),
                content: vec![maho_ai::types::ContentBlock::text("Operation aborted")],
                details: None,
                usage: None,
                added_tool_names: None,
                nested_calls: None,
                is_error: true,
                timestamp: 0,
            })
            .into(),
        ];
        let result = should_queue_goal_continuation_after_agent_end(Some(&goal), false, &messages);
        assert!(!result);
    }
    // Mirrors upstream `goal-continuation-verdict.test.ts` cases beyond the ones above.
    #[test]
    fn denies_not_eligible_across_path_and_goal_gates() {
        let paused = Goal {
            status: GoalStatus::Paused,
            ..goal()
        };
        assert_eq!(
            evaluate_goal_continuation(&input(&paused)),
            GoalContinuationVerdict::Deny(DenyReason::NotEligible)
        );
        let active = goal();
        let mut pending = input(&active);
        pending.has_pending_messages = true;
        assert_eq!(
            evaluate_goal_continuation(&pending),
            GoalContinuationVerdict::Deny(DenyReason::NotEligible)
        );
        let mut unclean = input(&active);
        unclean.last_stop_reason = Some(StopReason::Error);
        assert_eq!(
            evaluate_goal_continuation(&unclean),
            GoalContinuationVerdict::Deny(DenyReason::NotEligible)
        );
        for path in [
            GoalContinuationPath::MonitorDelayed,
            GoalContinuationPath::UserGrace,
            GoalContinuationPath::SessionStart,
        ] {
            let mut not_idle = input(&active);
            not_idle.path = path;
            not_idle.is_idle = false;
            assert_eq!(
                evaluate_goal_continuation(&not_idle),
                GoalContinuationVerdict::Deny(DenyReason::NotEligible),
                "{path:?}"
            );
        }
    }
    #[test]
    fn denies_with_no_progress_at_the_limit_on_every_counted_path_and_admits_below_it() {
        let at_limit = Goal {
            unattended_continuations: Some(1_000),
            no_progress_continuations: Some(GOAL_NO_PROGRESS_CONTINUATION_LIMIT),
            ..goal()
        };
        for path in [
            GoalContinuationPath::Immediate,
            GoalContinuationPath::UserGrace,
            GoalContinuationPath::SessionStart,
            GoalContinuationPath::SystemRecovery,
            GoalContinuationPath::ProviderRecovery,
        ] {
            let mut input = input(&at_limit);
            input.path = path;
            assert_eq!(
                evaluate_goal_continuation(&input),
                GoalContinuationVerdict::Deny(DenyReason::NoProgress),
                "{path:?}"
            );
        }
        let below = Goal {
            no_progress_continuations: Some(GOAL_NO_PROGRESS_CONTINUATION_LIMIT - 1),
            ..goal()
        };
        assert!(matches!(
            evaluate_goal_continuation(&input(&below)),
            GoalContinuationVerdict::Continue { .. }
        ));
    }
    #[test]
    fn cap_admits_below_the_boundary_and_denies_at_it() {
        let active = goal();
        let mut input = input(&active);
        input.consecutive_continuations = GOAL_CONTINUATION_CAP - 1;
        assert!(matches!(
            evaluate_goal_continuation(&input),
            GoalContinuationVerdict::Continue { .. }
        ));
        input.consecutive_continuations = GOAL_CONTINUATION_CAP;
        assert_eq!(
            evaluate_goal_continuation(&input),
            GoalContinuationVerdict::Deny(DenyReason::Cap)
        );
    }
    #[test]
    fn per_path_eligibility_survives_an_unclean_stop() {
        let active = goal();
        for path in [
            GoalContinuationPath::MonitorDelayed,
            GoalContinuationPath::UserGrace,
            GoalContinuationPath::SessionStart,
        ] {
            let mut input = input(&active);
            input.path = path;
            input.last_stop_reason = Some(StopReason::Error);
            assert!(
                matches!(
                    evaluate_goal_continuation(&input),
                    GoalContinuationVerdict::Continue { .. }
                ),
                "{path:?}"
            );
        }
        let mut system = input(&active);
        system.path = GoalContinuationPath::SystemRecovery;
        system.is_idle = false;
        system.last_stop_reason = Some(StopReason::Error);
        assert!(matches!(
            evaluate_goal_continuation(&system),
            GoalContinuationVerdict::Continue { .. }
        ));
    }
    #[test]
    fn malformed_tool_use_admits_only_when_no_tool_call_was_produced() {
        let active = goal();
        let mut input = input(&active);
        input.last_stop_reason = Some(StopReason::ToolUse);
        input.last_turn_was_malformed_tool_use = true;
        assert!(matches!(
            evaluate_goal_continuation(&input),
            GoalContinuationVerdict::Continue { .. }
        ));
        input.last_turn_was_malformed_tool_use = false;
        assert_eq!(
            evaluate_goal_continuation(&input),
            GoalContinuationVerdict::Deny(DenyReason::NotEligible)
        );
    }
    #[test]
    fn provider_recovery_stays_eligible_while_settling() {
        let active = goal();
        let mut input = input(&active);
        input.path = GoalContinuationPath::ProviderRecovery;
        input.is_idle = false;
        input.last_stop_reason = Some(StopReason::Aborted);
        assert!(matches!(
            evaluate_goal_continuation(&input),
            GoalContinuationVerdict::Continue { .. }
        ));
    }
    #[test]
    fn stall_notice_is_set_at_the_toolless_threshold() {
        let active = goal();
        for (streak, expected) in [
            (GOAL_STALL_TOOLLESS_THRESHOLD - 1, false),
            (GOAL_STALL_TOOLLESS_THRESHOLD, true),
            (GOAL_STALL_TOOLLESS_THRESHOLD + 1, true),
        ] {
            let mut input = input(&active);
            input.toolless_continuation_streak = streak;
            assert_eq!(
                evaluate_goal_continuation(&input),
                GoalContinuationVerdict::Continue {
                    prompt: ContinuationPrompt::Full,
                    stall_notice: expected
                }
            );
        }
    }
    #[test]
    fn hash_matches_the_pinned_constant_and_signature_ignores_updated_at() {
        assert_eq!(hash_assistant_text("Hello world"), "d58b3fa7");
        let hash = hash_assistant_text("Made progress");
        assert_eq!(
            build_goal_continuation_signature(
                &Goal {
                    updated_at: 1,
                    ..goal()
                },
                2,
                5,
                &hash
            ),
            format!("g:2/5:{hash}")
        );
        assert_eq!(
            build_goal_continuation_signature(
                &Goal {
                    updated_at: 9_999,
                    ..goal()
                },
                2,
                5,
                &hash
            ),
            format!("g:2/5:{hash}")
        );
    }
    #[test]
    fn policy_constants_match_pinned() {
        assert_eq!(GOAL_CONTINUATION_CAP, 8);
        assert_eq!(GOAL_STALL_TOOLLESS_THRESHOLD, 3);
        assert_eq!(GOAL_REPETITION_HASH_STREAK, 3);
        assert_eq!(GOAL_ASK_USER_WAIT_WAKE_LIMIT, 2);
        assert_eq!(GOAL_LENGTH_RECOVERY_LIMIT, 1);
        assert_eq!(GOAL_NO_PROGRESS_CONTINUATION_LIMIT, 60);
        assert_eq!(GOAL_TOOL_EFFECT_WINDOW, 256);
        assert_eq!(GOAL_USER_GRACE_DELAY_MS, 10_000);
    }
    #[test]
    fn todo_progress_compares_only_the_todo_part_of_the_signature() {
        let goal = goal();
        let mut input = input(&goal);
        input.last_continuation_signature = Some("g:2/5:aaaa");
        input.current_signature = Some("g:2/5:bbbb");
        assert!(!has_goal_todo_progress(
            Some("g:2/5:aaaa"),
            Some("g:2/5:bbbb")
        ));
        assert!(has_goal_continuation_progress(&input));
        assert!(has_goal_todo_progress(
            Some("g:2/5:aaaa"),
            Some("g:1/5:aaaa")
        ));
        assert!(!has_goal_todo_progress(None, Some("g:1/5:aaaa")));
    }
    fn tool_turn(
        name: &str,
        arguments: serde_json::Value,
        text: &str,
        is_error: bool,
    ) -> Vec<maho_agent::types::AgentMessage> {
        use maho_ai::types::{Message, ToolResultMessage};
        let serde_json::Value::Object(arguments) = arguments else {
            panic!("arguments must be an object")
        };
        let call = maho_ai::providers::faux::faux_assistant_message(
            vec![maho_ai::providers::faux::faux_tool_call(
                name,
                arguments,
                Some("call"),
            )],
            Default::default(),
        );
        let result: ToolResultMessage = serde_json::from_value(serde_json::json!({
            "role": "toolResult",
            "toolCallId": "call",
            "toolName": name,
            "content": [{"type": "text", "text": text}],
            "isError": is_error,
            "timestamp": 0
        }))
        .unwrap();
        vec![
            maho_agent::types::AgentMessage::Llm(Message::Assistant(std::sync::Arc::new(call))),
            maho_agent::types::AgentMessage::Llm(Message::ToolResult(result)),
        ]
    }
    #[test]
    fn failing_tool_turns_have_no_fingerprint() {
        assert_eq!(
            tool_effect_fingerprint(&tool_turn(
                "bash",
                serde_json::json!({"command":"bun test"}),
                "1 fail",
                true
            )),
            None
        );
        assert_eq!(tool_effect_fingerprint(&[]), None);
    }
    #[test]
    fn fingerprint_masks_run_to_run_noise_but_keeps_small_counters() {
        let run = |turn: u32| {
            tool_turn(
                "bash",
                serde_json::json!({"command": format!("bun test --bail={turn}; true")}),
                &format!(
                    "1 fail [{}.37ms]\nstarted 2026-10-17T18:{:02}:07Z pid {} run {:x}",
                    40 + turn,
                    turn % 60,
                    4100 + turn,
                    0x9f3a_2b10_u32 + turn
                ),
                false,
            )
        };
        assert_eq!(
            tool_effect_fingerprint(&run(1)),
            tool_effect_fingerprint(&run(2))
        );
        let poll = |turn: u32| {
            tool_turn(
                "bash_output",
                serde_json::json!({"bash_id":"bash_3"}),
                &format!("building {turn}/200 modules"),
                false,
            )
        };
        assert_ne!(
            tool_effect_fingerprint(&poll(1)),
            tool_effect_fingerprint(&poll(2))
        );
    }
    #[test]
    fn mutating_tool_arguments_stay_exact() {
        let edit = |turn: u32| {
            tool_turn(
                "edit",
                serde_json::json!({"path":"src/parser.ts","oldText":format!("limit = {turn}")}),
                "Edited src/parser.ts",
                false,
            )
        };
        assert_ne!(
            tool_effect_fingerprint(&edit(1)),
            tool_effect_fingerprint(&edit(2))
        );
        let sleep = |turn: u32| {
            tool_turn(
                "bash",
                serde_json::json!({"command":format!("sleep {turn}")}),
                "",
                false,
            )
        };
        assert_eq!(
            tool_effect_fingerprint(&sleep(1)),
            tool_effect_fingerprint(&sleep(7))
        );
    }
    #[test]
    fn narrowed_mask_keeps_positions_spaced_counts_and_small_numbers_visible() {
        let position = |line: u32| {
            tool_turn(
                "bash",
                serde_json::json!({"command": "bun test"}),
                &format!("parser.ts:{line}:30 failed"),
                false,
            )
        };
        assert_ne!(
            tool_effect_fingerprint(&position(12)),
            tool_effect_fingerprint(&position(13))
        );
        let spaced = |left: u32| {
            tool_turn(
                "bash",
                serde_json::json!({"command": "bun test"}),
                &format!("{left} m remaining"),
                false,
            )
        };
        assert_ne!(
            tool_effect_fingerprint(&spaced(3)),
            tool_effect_fingerprint(&spaced(4))
        );
        let attached = |ms: u32| {
            tool_turn(
                "bash",
                serde_json::json!({"command": "bun test"}),
                &format!("done in {ms}ms"),
                false,
            )
        };
        assert_eq!(
            tool_effect_fingerprint(&attached(250)),
            tool_effect_fingerprint(&attached(251))
        );
        let counter = |rows: u32| {
            tool_turn(
                "bash",
                serde_json::json!({"command": "bun test"}),
                &format!("{rows} rows written"),
                false,
            )
        };
        assert_ne!(
            tool_effect_fingerprint(&counter(1234567)),
            tool_effect_fingerprint(&counter(1234568))
        );
        let epoch = |at: u64| {
            tool_turn(
                "bash",
                serde_json::json!({"command": "bun test"}),
                &format!("at {at}"),
                false,
            )
        };
        assert_eq!(
            tool_effect_fingerprint(&epoch(1_700_000_000)),
            tool_effect_fingerprint(&epoch(1_700_000_001))
        );
        let word = |word: &str| {
            tool_turn(
                "bash",
                serde_json::json!({"command": "bun test"}),
                &format!("branch {word}"),
                false,
            )
        };
        assert_ne!(
            tool_effect_fingerprint(&word("deadbeef")),
            tool_effect_fingerprint(&word("cafebabe"))
        );
        assert_eq!(
            tool_effect_fingerprint(&word("abc12345")),
            tool_effect_fingerprint(&word("def67890"))
        );
    }
    // senpi dbe3480ea: a timed look at a wait spends neither the continuation cap nor the no-progress budget.
    #[test]
    fn a_timed_look_spends_neither_cap_nor_no_progress_budget() {
        let mut stored = goal();
        stored.no_progress_continuations = Some(GOAL_NO_PROGRESS_CONTINUATION_LIMIT);
        let mut input = input(&stored);
        input.path = GoalContinuationPath::MonitorDelayed;
        input.consecutive_continuations = GOAL_CONTINUATION_CAP;
        input.wait_look = true;
        assert!(matches!(
            evaluate_goal_continuation(&input),
            GoalContinuationVerdict::Continue { .. }
        ));
        input.wait_look = false;
        assert_eq!(
            evaluate_goal_continuation(&input),
            GoalContinuationVerdict::Deny(DenyReason::Cap)
        );
    }
    #[test]
    fn tool_call_signatures_mask_numbers_and_leave_results_out() {
        let turn = tool_turn(
            "bash",
            serde_json::json!({"command":"bun test 12"}),
            "ran 12",
            false,
        );
        assert_eq!(
            tool_call_signatures(&turn),
            vec!["bash:{\"command\":\"bun test #\"}".to_owned()]
        );
        // A failed turn has no signature: failing is never work.
        let failed = tool_turn(
            "bash",
            serde_json::json!({"command":"bun test 12"}),
            "1 fail",
            true,
        );
        assert!(tool_call_signatures(&failed).is_empty());
    }
    #[test]
    fn paused_monitors_told_in_reads_only_summary_notifications() {
        let message = |kinds: serde_json::Value| {
            maho_agent::types::AgentMessage::Custom(maho_agent::types::CustomAgentMessage::Custom(
                serde_json::from_value(serde_json::json!({
                    "role": "custom",
                    "customType": MONITOR_NOTIFICATION_CUSTOM_TYPE,
                    "content": "Monitor event",
                    "display": false,
                    "details": {"monitors": [{"id": "m1", "kinds": kinds}]},
                    "timestamp": 0
                }))
                .unwrap(),
            ))
        };
        assert_eq!(
            paused_monitors_told_in(&[message(serde_json::json!(["summary"]))]),
            vec!["m1".to_owned()]
        );
        assert!(paused_monitors_told_in(&[message(serde_json::json!(["line"]))]).is_empty());
    }
}
