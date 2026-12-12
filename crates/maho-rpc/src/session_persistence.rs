//! A session's persistence choice (`open_session.persistence`, senpi `core/session-persistence.ts`, senpi#7580):
//! `"none"` is the per-session `--no-session`. Such a session lives in memory only; nothing it does ever creates or
//! extends a file, so it is never switched to or imported into one, and nothing reopens it after a handoff.
use serde_json::Value;

/// HOST capability: this host honors `open_session.persistence: "none"`.
pub const SESSION_PERSISTENCE_NONE_CAPABILITY: &str = "session_persistence_none";
/// The refusal of a command that would give a memory-only session a file (`switch_session`, an import).
pub const RPC_ERROR_SESSION_NOT_PERSISTED: &str = "session_not_persisted";
/// `session_closed.reason` of a memory-only session a handoff ended: nothing reopens it, open a new one.
pub const NOT_PERSISTED_REASON: &str = "not_persisted";

/// Whether a validated `open_session.persistence` asks for a memory-only session.
pub fn is_memory_only(persistence: Option<&Value>) -> bool {
    persistence.and_then(Value::as_str) == Some("none")
}

/// Detail for an `open_session.persistence` the host refuses (senpi `ephemeralOpenError`): an unknown value, or
/// `"none"` with a `sessionPath` (it would be written) or `retain_on_disconnect: true` (a retained session is
/// recorded for a restart to reopen from its file).
pub fn ephemeral_open_error(
    persistence: Option<&Value>,
    names_session_path: bool,
    retain_on_disconnect: Option<bool>,
) -> Option<String> {
    let persistence = persistence?;
    match persistence.as_str() {
        Some("file") => None,
        Some("none") if names_session_path => {
            Some("persistence \"none\" takes no sessionPath.".to_owned())
        }
        Some("none") if retain_on_disconnect == Some(true) => {
            Some("persistence \"none\" cannot be combined with retain_on_disconnect.".to_owned())
        }
        Some("none") => None,
        _ => Some("persistence must be \"file\" or \"none\".".to_owned()),
    }
}

/// Commands that would give a memory-only session a file; they are refused `session_not_persisted`.
pub fn persists_session(command_type: &str) -> bool {
    matches!(
        command_type,
        "switch_session" | "import_jsonl" | "import_session"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // senpi#7580 `ephemeralOpenError`: an unknown value, or none with a path or retention, is refused.
    #[test]
    fn persistence_none_takes_no_path_and_no_retention_and_unknown_values_are_refused() {
        assert_eq!(ephemeral_open_error(None, true, Some(true)), None);
        assert_eq!(ephemeral_open_error(Some(&json!("file")), true, None), None);
        assert_eq!(
            ephemeral_open_error(Some(&json!("none")), false, Some(false)),
            None
        );
        assert!(
            ephemeral_open_error(Some(&json!("none")), true, None)
                .is_some_and(|reason| reason.contains("sessionPath"))
        );
        assert!(
            ephemeral_open_error(Some(&json!("none")), false, Some(true))
                .is_some_and(|reason| reason.contains("retain_on_disconnect"))
        );
        for bogus in [json!("bogus"), json!(7), json!(null)] {
            assert!(
                ephemeral_open_error(Some(&bogus), false, None)
                    .is_some_and(|reason| reason.contains("persistence"))
            );
        }
        assert!(is_memory_only(Some(&json!("none"))));
        assert!(!is_memory_only(Some(&json!("file"))));
        assert!(!is_memory_only(None));
        assert!(persists_session("switch_session"));
        assert!(persists_session("import_jsonl"));
        assert!(persists_session("import_session"));
        assert!(!persists_session("new_session"));
    }
}
