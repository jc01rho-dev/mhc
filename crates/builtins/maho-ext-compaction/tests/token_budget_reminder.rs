use maho_ext_compaction::token_budget_reminder::*;
fn reminder(tokens: f64, epoch: u64, state: TokenBudgetReminderState) -> TokenBudgetReminderResult {
    compute_token_budget_reminder(TokenBudgetReminderInput {
        context_tokens: tokens,
        context_window: 32000.0,
        threshold_tokens: 10000.0,
        lead_tokens: 500.0,
        compaction_epoch: epoch,
        state,
    })
}
#[test]
fn initial_state_has_no_epoch() {
    assert_eq!(create_initial_reminder_state().last_fired_epoch, None);
}
#[test]
fn in_zone_fires_once() {
    let r = reminder(9500.0, 1, create_initial_reminder_state());
    assert!(r.message.is_some());
    assert_eq!(r.next_state.last_fired_epoch, Some(1));
    assert_eq!(r.next_state.lease.unwrap().message, r.message.unwrap());
}
#[test]
fn upper_zone_boundary_is_inclusive() {
    assert!(
        reminder(9000.0, 1, create_initial_reminder_state())
            .message
            .is_some()
    );
}
#[test]
fn same_epoch_does_not_refire() {
    let s = TokenBudgetReminderState {
        last_fired_epoch: Some(1),
        lease: None,
    };
    assert!(reminder(9500.0, 1, s).message.is_none());
}
#[test]
fn new_epoch_refires() {
    let s = TokenBudgetReminderState {
        last_fired_epoch: Some(1),
        lease: None,
    };
    let r = reminder(9500.0, 2, s);
    assert!(r.message.is_some());
    assert_eq!(r.next_state.last_fired_epoch, Some(2));
}
#[test]
fn next_turn_clears_active_lease() {
    let s = reminder(9500.0, 1, create_initial_reminder_state()).next_state;
    let r = reminder(9500.0, 1, s);
    assert!(r.message.is_none());
    assert!(r.next_state.lease.is_none());
    assert_eq!(r.next_state.last_fired_epoch, Some(1));
}
#[test]
fn disable_clears_lease_and_preserves_epoch() {
    let s = reminder(9500.0, 1, create_initial_reminder_state()).next_state;
    let r = clear_token_budget_reminder_lease(s);
    assert!(r.lease.is_none());
    assert_eq!(r.last_fired_epoch, Some(1));
}
#[test]
fn above_zone_does_not_fire() {
    assert!(
        reminder(8999.0, 1, create_initial_reminder_state())
            .message
            .is_none()
    );
}
#[test]
fn at_and_past_threshold_do_not_fire() {
    for tokens in [10000.0, 10001.0] {
        assert!(
            reminder(tokens, 1, create_initial_reminder_state())
                .message
                .is_none()
        );
    }
}
#[test]
fn unchanged_state_preserves_values() {
    let s = TokenBudgetReminderState {
        last_fired_epoch: Some(3),
        lease: None,
    };
    assert_eq!(reminder(9500.0, 3, s.clone()).next_state, s);
}
fn entry(id: &str, kind: &str, data: serde_json::Value) -> maho_ext_api::SessionEntry {
    maho_ext_api::SessionEntry {
        id: id.into(),
        parent_id: None,
        timestamp: String::new(),
        kind: kind.into(),
        data,
    }
}
#[test]
fn persisted_epoch_is_initial_without_compaction() {
    let branch = [entry("u", "message", serde_json::json!({}))];
    assert_eq!(
        get_persisted_reminder_epoch(&branch),
        PersistedReminderEpoch {
            epoch: "initial".into(),
            delivered: false
        }
    );
    let delivered = [
        entry("u", "message", serde_json::json!({})),
        entry(
            "n",
            "custom_message",
            serde_json::json!({"details":{"tokenBudgetReminderEpoch":"initial"}}),
        ),
    ];
    assert!(get_persisted_reminder_epoch(&delivered).delivered);
}
#[test]
fn persisted_epoch_is_the_last_compaction_and_ignores_earlier_notices() {
    let branch = [
        entry(
            "n1",
            "custom_message",
            serde_json::json!({"details":{"tokenBudgetReminderEpoch":"initial"}}),
        ),
        entry("c1", "compaction", serde_json::json!({})),
        entry(
            "n2",
            "custom_message",
            serde_json::json!({"details":{"tokenBudgetReminderEpoch":"initial"}}),
        ),
    ];
    assert_eq!(
        get_persisted_reminder_epoch(&branch),
        PersistedReminderEpoch {
            epoch: "c1".into(),
            delivered: false
        }
    );
    let mut delivered = branch.to_vec();
    delivered.push(entry(
        "n3",
        "custom_message",
        serde_json::json!({"details":{"tokenBudgetReminderEpoch":"c1"}}),
    ));
    assert!(get_persisted_reminder_epoch(&delivered).delivered);
    let mut other = branch.to_vec();
    other.push(entry("n4", "custom", serde_json::json!({})));
    assert!(!get_persisted_reminder_epoch(&other).delivered);
}
// lat-turn/F5a: `before_agent_start` reads the epoch from `get_branch_tail(0, <compaction>)`, the
// branch back to its newest compaction (the whole branch without one), instead of the whole branch.
#[test]
fn persisted_epoch_of_the_compaction_tail_matches_the_whole_branch() {
    let typed = |id: &str, kind: &str, epoch: Option<&str>| {
        let mut data = serde_json::json!({ "type": kind });
        if let Some(epoch) = epoch {
            data["details"] = serde_json::json!({ "tokenBudgetReminderEpoch": epoch });
        }
        entry(id, kind, data)
    };
    let branches = [
        vec![
            typed("u", "message", None),
            typed("n", "custom_message", Some("initial")),
        ],
        vec![
            typed("n1", "custom_message", Some("initial")),
            typed("c1", "compaction", None),
            typed("u", "message", None),
        ],
        vec![
            typed("c1", "compaction", None),
            typed("n1", "custom_message", Some("c1")),
            typed("c2", "compaction", None),
            typed("n2", "custom_message", Some("c2")),
        ],
    ];
    for branch in branches {
        let start = branch
            .iter()
            .rposition(|entry| {
                entry.data.get("type").and_then(serde_json::Value::as_str) == Some("compaction")
            })
            .unwrap_or(0);
        assert_eq!(
            get_persisted_reminder_epoch(&branch[start..]),
            get_persisted_reminder_epoch(&branch)
        );
    }
}
