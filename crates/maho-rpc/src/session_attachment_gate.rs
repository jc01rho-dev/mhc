//! Socket ownership gate (senpi `session-attachment-gate.ts`): checked before lifecycle routing AND before worker
//! dispatch. Effect-free reads stay exempt; every other session command requires an attachment by default.
use std::collections::HashMap;

/// Effect-based reads only. New session commands require attachment by default.
pub const ATTACH_GATE_EXEMPT: &[&str] = &[
    "get_protocol_info",
    "list_sessions",
    "subscribe_sessions",
    "unsubscribe_sessions",
    "get_subscription_limits",
    "warm",
    "park_session",
    "claim_session",
    "detach_connection",
    "open_session",
    "attach_session",
    "reclaim_session",
    "get_effect_status",
    // senpi#7107: a session-less observing read of extension state never attaches.
    "read_extension_state",
    "get_state",
    "get_snapshot",
    "get_messages",
    "get_entries",
    "get_tree",
    "get_fork_messages",
    "get_last_assistant_text",
    "get_media",
    "get_commands",
    "get_loaded_surfaces",
    "get_available_models",
    "get_available_thinking_levels",
    // senpi#4171: the per-model level, an observing read like the available levels (method class `observe`).
    "get_model_thinking_level",
    "get_fast_mode",
    "get_session_stats",
    "get_pending_inputs",
    "get_steering_messages",
    "get_follow_up_messages",
    "get_auth_providers",
    "get_provider_accounts",
    "resolve_path",
    "memory_report",
    "eval_cells.list",
    "eval_cells.peek",
    "check_reload_veto",
];

/// `<BRAND>_RPC_REQUIRE_ATTACH=1` turns the warning into a `session_not_attached` refusal.
pub const REQUIRE_ATTACH_ENV_SUFFIX: &str = "RPC_REQUIRE_ATTACH";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentGate {
    Pass,
    /// Not attached, not yet enforced: the host warns on stderr (refused from the next release).
    Warn(String),
    Refuse,
}

/// A client-chosen id as one log token: control characters and quotes escaped, so it never adds a line.
fn log_safe(value: &str) -> String {
    let quoted = serde_json::to_string(value).unwrap_or_default();
    quoted[1..quoted.len().saturating_sub(1).max(1)].to_owned()
}

/// senpi `attachmentGate`: `owner` is the requesting connection (absent on stdio), `attached` whether it holds the
/// session.
pub fn attachment_gate(
    owner: Option<&str>,
    command: &str,
    session_id: Option<&str>,
    attached: bool,
    env: impl FnOnce() -> HashMap<String, String>,
) -> AttachmentGate {
    if owner.is_none() || ATTACH_GATE_EXEMPT.contains(&command) {
        return AttachmentGate::Pass;
    }
    let Some(session_id) = session_id else {
        return AttachmentGate::Pass;
    };
    // senpi#9805: `move_session` names the session it works on by its file. Its one `sessionId` is the id a `copy`
    // is to be made under: no session has it yet, so nobody can be attached to it.
    if command == "move_session" {
        return AttachmentGate::Pass;
    }
    if matches!(
        command,
        "close_session" | "set_session_context" | "release_attachment"
    ) || attached
    {
        return AttachmentGate::Pass;
    }
    // Read per refusal, like upstream's `process.env` lookup, and only on the unattached path.
    if maho_core::brand::env_value(REQUIRE_ATTACH_ENV_SUFFIX, &env()).as_deref() == Some("1") {
        return AttachmentGate::Refuse;
    }
    AttachmentGate::Warn(format!(
        "senpi rpc host: {command} on {} from a connection not attached to it (refused from the next release)",
        log_safe(session_id)
    ))
}

/// The `errorData` a refused command carries.
pub fn not_attached_detail() -> serde_json::Value {
    serde_json::json!({
        "reason": "this connection is not attached to that session",
        "action": "attach first with attach_session { sessionId, durableSessionId } or open_session { sessionPath }",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    // senpi#9805: move_session names its session by file and its sessionId is the id a copy is made under, so a
    // connected client asking for a copy is not refused as unattached.
    #[test]
    fn a_connected_client_asking_for_move_session_passes_even_with_require_attach() {
        let env = HashMap::from([("SENPI_RPC_REQUIRE_ATTACH".to_owned(), "1".to_owned())]);
        assert_eq!(
            attachment_gate(
                Some("client"),
                "move_session",
                Some("new-session-id"),
                false,
                || env.clone()
            ),
            AttachmentGate::Pass
        );
    }

    #[test]
    fn reads_stdio_and_attached_pass_and_others_warn_or_refuse() {
        let env = HashMap::new();
        assert_eq!(
            attachment_gate(None, "prompt", Some("s"), false, || env.clone()),
            AttachmentGate::Pass
        );
        assert_eq!(
            attachment_gate(Some("c"), "get_state", Some("s"), false, || env.clone()),
            AttachmentGate::Pass
        );
        assert_eq!(
            attachment_gate(Some("c"), "prompt", None, false, || env.clone()),
            AttachmentGate::Pass
        );
        assert_eq!(
            attachment_gate(Some("c"), "prompt", Some("s"), true, || env.clone()),
            AttachmentGate::Pass
        );
        assert_eq!(
            attachment_gate(Some("c"), "close_session", Some("s"), false, || env.clone()),
            AttachmentGate::Pass
        );
        let AttachmentGate::Warn(line) =
            attachment_gate(Some("c"), "prompt", Some("a\"\nb"), false, || env.clone())
        else {
            panic!("expected a warning");
        };
        assert!(!line.contains('\n') && line.contains("a\\\"\\nb"));
        let env = HashMap::from([("SENPI_RPC_REQUIRE_ATTACH".to_owned(), "1".to_owned())]);
        assert_eq!(
            attachment_gate(Some("c"), "prompt", Some("s"), false, || env.clone()),
            AttachmentGate::Refuse
        );
    }

    // senpi#4171: get_model_thinking_level is an observing read (method class `observe`) like its sibling
    // get_available_thinking_levels, so an observer that does not hold the session is served it.
    #[test]
    fn serves_an_unattached_observer_both_thinking_level_reads() {
        let env = HashMap::new();
        for read in ["get_available_thinking_levels", "get_model_thinking_level"] {
            assert!(
                ATTACH_GATE_EXEMPT.contains(&read),
                "{read} must stay exempt from the attach gate"
            );
            assert_eq!(
                attachment_gate(Some("stranger"), read, Some("s"), false, || env.clone()),
                AttachmentGate::Pass,
                "{read} must reach an unattached observer"
            );
        }
    }

    // senpi#7107: a session-less observing read of extension state reaches an unattached observer, refreshes
    // no session's activity and starts no work (it passes the held guard too).
    #[test]
    fn the_extension_read_is_an_observing_read_everywhere() {
        let env = HashMap::new();
        let read = "read_extension_state";
        assert!(
            ATTACH_GATE_EXEMPT.contains(&read),
            "{read} must stay exempt from the attach gate"
        );
        assert_eq!(
            attachment_gate(Some("stranger"), read, Some("s"), false, || env.clone()),
            AttachmentGate::Pass,
            "{read} must reach an unattached observer"
        );
        assert_eq!(
            crate::method_effects::method_effect(read),
            Some(crate::method_effects::MethodEffect::Read),
            "{read} must be an effect-free read"
        );
        assert!(
            !crate::session_command_activity::refreshes_session_activity(read),
            "{read} must not refresh a session's idle clock"
        );
        assert!(
            !crate::session_held::requires_session_held_check(read),
            "{read} must not be refused as new work on a held session"
        );
    }
}
