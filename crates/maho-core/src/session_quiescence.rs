//! Port of senpi `packages/coding-agent/src/core/session-quiescence.ts`.
//!
//! Reports why a session is quiet or blocked alongside each state snapshot
//! (senpi#8849).

use crate::session_lifecycle_types::{
    HumanWaitKind, LifecycleHoldKind, SessionLifecycle, SessionLifecycleState,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionQuiescence {
    pub version: u64,
    pub seq: u64,
    pub epoch: u64,
    pub human_input_revision: u64,
    pub quiet: bool,
    pub reason: String,
    pub blockers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "retryAtMs")]
    pub retry_at_ms: Option<u64>,
}

pub struct SessionQuiescenceFacts {
    pub lifecycle: SessionLifecycle,
    pub holds: Vec<String>,
    pub activity_busy: bool,
    pub is_streaming: bool,
    pub is_compacting: bool,
    pub is_bash_running: bool,
    pub run_paused: bool,
    pub pending_message_count: usize,
    pub paused_held_input_count: usize,
    pub pending_questions: usize,
    pub pending_dialogs: usize,
    pub retry_wait_until: Option<String>,
    pub engine_turn_cap: bool,
    pub blocked_by_history: bool,
}

pub struct SessionQuiescenceLive {
    pub input_admission_pending: bool,
    pub pending_delivery: bool,
    pub retrying: bool,
}

fn lifecycle_hold_kind_str(kind: LifecycleHoldKind) -> &'static str {
    match kind {
        LifecycleHoldKind::SessionHold => "session_hold",
        LifecycleHoldKind::RunFence => "run_fence",
        LifecycleHoldKind::InheritedHold => "inherited_hold",
        LifecycleHoldKind::Unattended => "unattended",
    }
}

fn human_wait_kind_str(kind: HumanWaitKind) -> &'static str {
    match kind {
        HumanWaitKind::Question => "question",
        HumanWaitKind::Approval => "approval",
        HumanWaitKind::GoalBlocked => "goal_blocked",
        HumanWaitKind::GoalPaused => "goal_paused",
        HumanWaitKind::Stalled => "stalled",
        HumanWaitKind::InterruptedRun => "interrupted_run",
    }
}

pub fn session_quiescence(
    facts: &SessionQuiescenceFacts,
    live: &SessionQuiescenceLive,
) -> SessionQuiescence {
    let lifecycle = &facts.lifecycle;
    let mut blockers: Vec<String> = Vec::new();
    let mut add = |value: String| {
        if !blockers.contains(&value) {
            blockers.push(value);
        }
    };

    if lifecycle.restoring {
        add("restoring".to_owned());
    }
    if facts.is_streaming || lifecycle.activity.is_some() {
        add("running".to_owned());
    }
    if facts.is_compacting {
        add("compacting".to_owned());
    }
    if facts.is_bash_running {
        add("bash".to_owned());
    }
    if live.input_admission_pending {
        add("input_admission".to_owned());
    }
    if facts.pending_message_count > 0 || facts.paused_held_input_count > 0 || live.pending_delivery
    {
        add("pending_messages".to_owned());
    }
    if facts.activity_busy {
        add("session_work".to_owned());
    }
    if lifecycle.run_paused || facts.run_paused {
        add("run_paused".to_owned());
    }
    if facts.engine_turn_cap {
        add("engine_turn_cap".to_owned());
    }
    if facts.blocked_by_history {
        add("blocked_by_history".to_owned());
    }
    if facts.pending_questions > 0 {
        add("question".to_owned());
    }
    if facts.pending_dialogs > 0 {
        add("dialog".to_owned());
    }
    if let Some(waits) = &lifecycle.waiting_on {
        if waits.children > 0 {
            add("children".to_owned());
        }
        if !waits.background.is_empty() || waits.background_omitted.unwrap_or(0) > 0 {
            add("background".to_owned());
        }
    }

    let mut retry_at_ms = lifecycle
        .failure
        .as_ref()
        .and_then(|failure| failure.retry_at_ms);
    if let Some(until) = &facts.retry_wait_until
        && let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(until)
    {
        let millis = parsed.timestamp_millis();
        if millis >= 0 {
            let millis = millis as u64;
            retry_at_ms = Some(retry_at_ms.map_or(millis, |current| current.min(millis)));
        }
    }
    if let Some(waits) = &lifecycle.waiting_on {
        for background in &waits.background {
            if let Some(value) = background.retry_at_ms {
                retry_at_ms = Some(retry_at_ms.map_or(value, |current| current.min(value)));
            }
        }
    }
    if retry_at_ms.is_some() || facts.retry_wait_until.is_some() || live.retrying {
        add("retry".to_owned());
    }

    let mut unattended = false;
    let mut all_holds: Vec<String> = Vec::new();
    if let Some(holds) = &lifecycle.holds {
        for hold in holds {
            all_holds.push(lifecycle_hold_kind_str(hold.kind).to_owned());
        }
    }
    for hold in &facts.holds {
        all_holds.push(hold.clone());
    }
    for kind in &all_holds {
        if kind == "unattended" {
            unattended = true;
        } else {
            add(kind.clone());
        }
    }

    let mut stalled = false;
    if let Some(waits) = &lifecycle.waiting_on {
        for wait in &waits.human {
            let kind = human_wait_kind_str(wait.kind);
            if kind == "stalled" {
                stalled = true;
            } else {
                add(kind.to_owned());
            }
        }
    }

    match lifecycle.state {
        SessionLifecycleState::Running => add("running".to_owned()),
        SessionLifecycleState::WaitingChildren => add("children".to_owned()),
        SessionLifecycleState::WaitingBackground => add("background".to_owned()),
        SessionLifecycleState::WaitingHuman => {
            let no_human = lifecycle
                .waiting_on
                .as_ref()
                .map(|waits| waits.human.is_empty())
                .unwrap_or(true);
            if no_human {
                add("human_wait".to_owned());
            }
        }
        SessionLifecycleState::Paused => add("run_paused".to_owned()),
        SessionLifecycleState::Held => {
            let no_holds = lifecycle
                .holds
                .as_ref()
                .map(|holds| holds.is_empty())
                .unwrap_or(true)
                && facts.holds.is_empty();
            if no_holds {
                add("held".to_owned());
            }
        }
        SessionLifecycleState::Done
        | SessionLifecycleState::Failed
        | SessionLifecycleState::Cancelled => {}
        _ => add("session_work".to_owned()),
    }

    let quiet = blockers.is_empty();
    let reason = if !quiet {
        "blocked"
    } else if unattended {
        "unattended"
    } else if stalled {
        "stalled"
    } else if lifecycle.epoch == 0 {
        "idle"
    } else {
        "ended"
    };

    SessionQuiescence {
        version: 1,
        seq: lifecycle.seq,
        epoch: lifecycle.epoch,
        human_input_revision: lifecycle.human_input_revision,
        quiet,
        reason: reason.to_owned(),
        blockers,
        retry_at_ms,
    }
}
