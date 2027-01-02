//! `/goal-wake` (senpi d5c7a6d8b): the per-session goal wake mode and its operator status.

use crate::wait_progress::GoalWaitKind;
use maho_ext_api::{SessionEntry, SessionManager};
use serde_json::Value;

pub const GOAL_WAKE_MODE_ENTRY_TYPE: &str = "goal-wake-mode";
pub const GOAL_WAKE_USAGE: &str = "Usage: /goal-wake [lanes|default|status]";

/// `lanes` parks the periodic Goal monitor while a notifying child lane is live. `default` keeps the
/// configured backstop behavior. The mode is stored per session; a fork or a new session never
/// inherits it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GoalWakeMode {
    #[default]
    Default,
    Lanes,
}

impl GoalWakeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Lanes => "lanes",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "default" => Some(Self::Default),
            "lanes" => Some(Self::Lanes),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParsedGoalWakeCommand {
    Show,
    Set(GoalWakeMode),
    Help,
}

/// Extra words are rejected instead of becoming an objective: this command must never mutate a goal.
pub fn parse_goal_wake_command(raw_args: &str) -> ParsedGoalWakeCommand {
    match raw_args.trim().to_lowercase().as_str() {
        "" | "status" => ParsedGoalWakeCommand::Show,
        "lanes" => ParsedGoalWakeCommand::Set(GoalWakeMode::Lanes),
        "default" => ParsedGoalWakeCommand::Set(GoalWakeMode::Default),
        _ => ParsedGoalWakeCommand::Help,
    }
}

pub fn goal_wake_mode_entry_data(mode: GoalWakeMode, session_id: &str) -> Value {
    serde_json::json!({"version": 1, "mode": mode.as_str(), "sessionId": session_id})
}

fn entry_mode(data: &Value) -> Option<(GoalWakeMode, &str)> {
    if data.get("version").and_then(Value::as_i64) != Some(1) {
        return None;
    }
    let mode = GoalWakeMode::parse(data.get("mode").and_then(Value::as_str)?)?;
    let session_id = data.get("sessionId").and_then(Value::as_str)?;
    Some((mode, session_id))
}

/// The mode this session recorded last, read over the whole history so a branch switch or
/// compaction cannot drop it. Entries copied into a fork carry the parent's id, so the fork reads
/// `default`.
pub fn read_goal_wake_mode_from_entries(
    entries: &[SessionEntry],
    session_id: &str,
) -> GoalWakeMode {
    for entry in entries.iter().rev() {
        if entry.kind != "custom"
            || entry.data.get("customType").and_then(Value::as_str)
                != Some(GOAL_WAKE_MODE_ENTRY_TYPE)
        {
            continue;
        }
        let Some(data) = entry.data.get("data") else {
            continue;
        };
        let Some((mode, owner)) = entry_mode(data) else {
            continue;
        };
        if owner != session_id {
            continue;
        }
        return mode;
    }
    GoalWakeMode::Default
}

pub fn read_goal_wake_mode(session_manager: &dyn SessionManager) -> GoalWakeMode {
    read_goal_wake_mode_from_entries(&session_manager.get_entries(), session_manager.session_id())
}

#[derive(Clone, Debug, PartialEq)]
pub struct GoalWakeState {
    pub mode: GoalWakeMode,
    pub goal_active: bool,
    pub child_count: f64,
    pub wake_source_count: f64,
    pub question_pending: bool,
    pub scheduled: Option<GoalWaitKind>,
    pub effective: bool,
    pub parked: bool,
}

fn count_text(count: f64) -> String {
    if count.fract() == 0.0 {
        format!("{}", count as u64)
    } else {
        format!("{count}")
    }
}

fn lane_count_label(count: f64) -> String {
    if count == 1.0 {
        "1 child lane".into()
    } else {
        format!("{} child lanes", count_text(count))
    }
}

fn describe_timer(state: &GoalWakeState) -> String {
    if state.parked {
        return "parked by /goal-wake lanes".into();
    }
    match state.scheduled {
        None => "not armed".into(),
        Some(kind) => format!("armed ({})", crate::wait_progress::wait_kind_name(kind)),
    }
}

/// Concise operator status. It names the cache cost without claiming the producer's counts are a
/// health check.
pub fn format_goal_wake_status(state: &GoalWakeState) -> String {
    let mut lines = vec![format!("Goal wake mode: {}", state.mode.as_str())];
    if !state.goal_active {
        lines.push(
            "Effective: no active goal; the mode applies to this session's next goal.".into(),
        );
    } else if state.effective {
        lines.push(format!(
            "Effective: periodic Goal monitor turns paused while {} live.",
            lane_count_label(state.child_count)
        ));
    } else if state.mode == GoalWakeMode::Lanes && state.question_pending {
        lines.push(
            "Effective: default scheduling while a question is pending; its deadline is kept."
                .into(),
        );
    } else if state.mode == GoalWakeMode::Lanes {
        lines.push("Effective: default scheduling; no live child lanes.".into());
    } else {
        lines.push("Effective: default scheduling.".into());
    }
    lines.push(if state.wake_source_count == 0.0 {
        "Live: no wake sources.".into()
    } else {
        format!(
            "Live: {}, {} wake source{}.",
            lane_count_label(state.child_count),
            count_text(state.wake_source_count),
            if state.wake_source_count == 1.0 {
                ""
            } else {
                "s"
            }
        )
    });
    lines.push(format!("Monitor timer: {}.", describe_timer(state)));
    if state.effective {
        lines.push(
            "Deliveries, questions, provider recovery, pause and Stop are unchanged; prompt cache may expire.".into(),
        );
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(data: Value) -> SessionEntry {
        SessionEntry {
            id: "e".into(),
            parent_id: None,
            timestamp: "0".into(),
            kind: "custom".into(),
            data: serde_json::json!({"customType": GOAL_WAKE_MODE_ENTRY_TYPE, "data": data}),
        }
    }

    #[test]
    fn extra_words_are_rejected_instead_of_becoming_a_mode() {
        assert_eq!(parse_goal_wake_command(""), ParsedGoalWakeCommand::Show);
        assert_eq!(
            parse_goal_wake_command(" status "),
            ParsedGoalWakeCommand::Show
        );
        assert_eq!(
            parse_goal_wake_command("LANES"),
            ParsedGoalWakeCommand::Set(GoalWakeMode::Lanes)
        );
        assert_eq!(
            parse_goal_wake_command("default"),
            ParsedGoalWakeCommand::Set(GoalWakeMode::Default)
        );
        assert_eq!(
            parse_goal_wake_command("lanes now"),
            ParsedGoalWakeCommand::Help
        );
    }

    #[test]
    fn a_fork_that_copies_the_parents_entry_reads_default() {
        let parent = entry(goal_wake_mode_entry_data(GoalWakeMode::Lanes, "parent"));
        assert_eq!(
            read_goal_wake_mode_from_entries(std::slice::from_ref(&parent), "parent"),
            GoalWakeMode::Lanes
        );
        assert_eq!(
            read_goal_wake_mode_from_entries(&[parent], "fork"),
            GoalWakeMode::Default
        );
    }

    #[test]
    fn the_last_entry_for_this_session_wins_and_malformed_ones_are_skipped() {
        let entries = vec![
            entry(goal_wake_mode_entry_data(GoalWakeMode::Lanes, "s")),
            entry(serde_json::json!({"version": 2, "mode": "lanes", "sessionId": "s"})),
            entry(goal_wake_mode_entry_data(GoalWakeMode::Default, "s")),
            entry(serde_json::json!({"version": 1, "mode": "bogus", "sessionId": "s"})),
        ];
        assert_eq!(
            read_goal_wake_mode_from_entries(&entries, "s"),
            GoalWakeMode::Default
        );
    }

    #[test]
    fn status_names_the_parked_monitor_and_never_claims_a_health_check() {
        let state = GoalWakeState {
            mode: GoalWakeMode::Lanes,
            goal_active: true,
            child_count: 2.0,
            wake_source_count: 3.0,
            question_pending: false,
            scheduled: Some(GoalWaitKind::Monitor),
            effective: true,
            parked: true,
        };
        let text = format_goal_wake_status(&state);
        assert!(text.contains("Goal wake mode: lanes"));
        assert!(text.contains("while 2 child lanes live"));
        assert!(text.contains("Live: 2 child lanes, 3 wake sources."));
        assert!(text.contains("Monitor timer: parked by /goal-wake lanes."));
        assert!(!text.to_lowercase().contains("healthy"));
    }
}
