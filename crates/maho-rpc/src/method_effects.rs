//! What each inbound record does to the host's work (senpi `method-effects.ts`, senpi#4324). The host decisions
//! that read an effect use this one table instead of keeping lists of their own:
//! - `Read` answers without starting or changing work: it never refreshes a session's activity
//!   (`session_command_activity`), and a client that marks it `observe: true` does not occupy the host
//!   (`host_observe_request`).
//! - `NewWork` starts, extends or queues model work. No host decision holds it back since senpi#8345 (a handover
//!   refuses nothing); the table keeps upstream's classification.
//! - `Other` is everything else.
//!
//! A type the table does not own has no effect: it refreshes activity and is never an observing read.

/// What a record does to the host's work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MethodEffect {
    Read,
    NewWork,
    Other,
}

use MethodEffect::{NewWork, Other, Read};

/// Every wire record type the host knows, with its effect (senpi `RPC_METHOD_EFFECT`).
pub const METHOD_EFFECTS: &[(&str, MethodEffect)] = &[
    ("get_protocol_info", Read),
    ("get_subscription_limits", Read),
    ("list_sessions", Read),
    ("list_background", Read),
    ("list_hands", Read),
    ("get_state", Read),
    ("get_snapshot", Read),
    ("get_entries", Read),
    ("read_extension_state", Read),
    ("get_messages", Read),
    ("get_tree", Read),
    ("get_fork_messages", Read),
    ("get_last_assistant_text", Read),
    ("get_session_stats", Read),
    ("get_effect_status", Read),
    ("get_pending_inputs", Read),
    ("get_follow_up_messages", Read),
    ("get_steering_messages", Read),
    ("get_commands", Read),
    ("get_loaded_surfaces", Read),
    ("get_project_trust", Read),
    ("get_available_models", Read),
    ("get_available_thinking_levels", Read),
    ("get_model_thinking_level", Read),
    ("get_fast_mode", Read),
    ("get_media", Read),
    ("memory_report", Read),
    ("eval_cells.list", Read),
    ("eval_cells.peek", Read),
    ("prompt", NewWork),
    ("steer", NewWork),
    ("follow_up", NewWork),
    ("abort", Other),
    ("interrupt", Other),
    ("abort_retry", Other),
    ("abort_compaction", Other),
    ("abort_branch_summary", Other),
    ("compact", NewWork),
    ("clear_queue", Other),
    ("dequeue_message", Other),
    ("edit_queued_message", Other),
    ("hold_input", Other),
    ("withdraw_held_input", Other),
    ("append_user_message", NewWork),
    ("edit_user_message", NewWork),
    ("continue_from_leaf", NewWork),
    ("navigate_tree", Other),
    ("set_label", Other),
    ("set_session_name", Other),
    ("set_session_archived", Other),
    ("set_session_settled", Other),
    ("set_thinking_level", Other),
    ("set_model", Other),
    ("set_auto_compaction", Other),
    ("set_permission_preset", Other),
    ("set_retry_fallback", Other),
    ("pause_for_run", Other),
    ("cancel_for_run", Other),
    ("resume_for_run", Other),
    ("wake", NewWork),
    ("admit_external_message", NewWork),
    ("release_tool_barrier", Other),
    ("request_self_settle", Other),
    ("eval_cells.stop", Other),
    ("append_session_entry", Other),
    ("extension_ui_response", Other),
    ("extension_ui_progress", Other),
    ("new_session", Other),
    ("open_session", Other),
    ("claim_session", Other),
    ("park_session", Other),
    ("resume_session", NewWork),
    ("fork", Other),
    ("clone", Other),
    ("close_session", Other),
    ("retire_session", Other),
    ("unload_session", Other),
    ("set_session_context", Other),
    ("set_telemetry_consent", Other),
    ("attach_session", Other),
    ("select_hand", Other),
    ("bash", NewWork),
    ("abort_bash", Other),
    ("record_bash_result", Other),
    ("cleanup_bash_output", Other),
    ("extension_request", Other),
    ("reload", Other),
    ("check_reload_veto", Other),
    ("resolve_path", Read),
    ("find_session", Other),
    ("list_remembered_permissions", Read),
    ("remove_remembered_permission", Other),
    ("login_start", Other),
    ("login_cancel", Other),
    ("login_api_key", Other),
    ("logout", Other),
    ("verify_api_key", Other),
    ("get_auth_providers", Read),
    ("get_provider_accounts", Read),
    ("account_order", Other),
    ("account_pin", Other),
    ("account_remove", Other),
    ("account_reset", Other),
    ("test_provider_account", Other),
    ("set_favorite_models", Other),
    ("set_scoped_models", Other),
    ("cycle_model", Other),
    ("cycle_thinking_level", Other),
    ("set_fast_mode", Other),
    ("set_steering_mode", Other),
    ("set_follow_up_mode", Other),
    ("set_auto_retry", Other),
    ("set_project_trust", Other),
    ("get_project_settings", Read),
    ("set_project_setting", Other),
    ("read_project_file", Read),
    ("write_project_file", Other),
    ("get_project_mcp_servers", Read),
    ("set_project_mcp_servers", Other),
    ("read_project_skill_file", Read),
    ("write_project_skill_file", Other),
    ("read_user_skill_file", Read),
    ("write_user_skill_file", Other),
    ("edit_assistant_message", NewWork),
    ("send_custom_message", NewWork),
    ("switch_session", Other),
    ("import_jsonl", Other),
    ("export_html", Other),
    ("export_jsonl", Other),
    ("drain_if_idle", Other),
    ("set_client_info", Other),
    ("subscribe_sessions", Read),
    ("unsubscribe_sessions", Read),
    ("record_user_activity", Other),
    ("detach_connection", Other),
    ("release_session", Other),
    ("warm", Other),
    ("host_response", Other),
    ("release_attachment", Other),
    ("reclaim_session", Other),
    ("move_session", Other),
    ("get_recovery_page", Read),
    ("release_recovery", Read),
    ("cancel_attempt", Other),
    ("reset_stream", Other),
];

/// The effect of a record type, or `None` for a type the table does not own.
pub fn method_effect(command_type: &str) -> Option<MethodEffect> {
    METHOD_EFFECTS
        .iter()
        .find_map(|(name, effect)| (*name == command_type).then_some(*effect))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_observe_request::is_observing_request;
    use crate::session_command_activity::refreshes_session_activity;
    use std::collections::HashSet;

    // Admitted as observing whatever the record says (`is_observing_request`): they open nothing and hold nothing.
    const OBSERVING_UNMARKED: [&str; 2] = ["warm", "park_session"];

    fn observing_when_marked(command_type: &str) -> bool {
        is_observing_request(
            &serde_json::json!({"type": command_type, "observe": true}).to_string(),
        )
    }

    #[test]
    fn every_record_type_has_one_effect() {
        let mut seen = HashSet::new();
        for (name, _) in METHOD_EFFECTS {
            assert!(seen.insert(*name), "{name} is listed twice");
        }
    }

    #[test]
    fn the_observing_and_activity_rules_agree_for_every_record_type() {
        let disagreements: Vec<&str> = METHOD_EFFECTS
            .iter()
            .map(|(name, _)| *name)
            .filter(|name| {
                !OBSERVING_UNMARKED.contains(name)
                    && observing_when_marked(name) == refreshes_session_activity(name)
            })
            .collect();
        assert_eq!(disagreements, Vec::<&str>::new());
    }

    #[test]
    fn exactly_the_reads_are_observing_and_leave_activity_alone() {
        for (name, effect) in METHOD_EFFECTS {
            if !OBSERVING_UNMARKED.contains(name) {
                assert_eq!(
                    observing_when_marked(name),
                    *effect == Read,
                    "{name} observing"
                );
            }
            assert_eq!(
                refreshes_session_activity(name),
                *effect != Read,
                "{name} activity"
            );
        }
    }

    #[test]
    fn a_type_the_table_does_not_own_refreshes_activity_and_never_observes() {
        assert_eq!(method_effect("zz_unclassified_probe"), None);
        assert!(refreshes_session_activity("zz_unclassified_probe"));
        assert!(!observing_when_marked("zz_unclassified_probe"));
    }
}
