//! `runners/rpc-host/session-wire.ts` (v5.1.52 additions): typed input refusals of a hosted session.

use crate::host::HostError;

/// `HostSessionUnresponsiveError`: nothing was sent; the same session can accept input once its
/// state probes recover.
pub const HOST_SESSION_UNRESPONSIVE_CODE: &str = "unresponsive";
pub const HOST_SESSION_UNRESPONSIVE_MESSAGE: &str =
    "the session is unresponsive; input can be retried when it responds";

pub fn host_session_unresponsive_error() -> HostError {
    HostError {
        message: HOST_SESSION_UNRESPONSIVE_MESSAGE.to_string(),
    }
}

/// Whether an input failure is the retryable "unresponsive" refusal.
pub fn is_host_session_unresponsive(error: &HostError) -> bool {
    error.message == HOST_SESSION_UNRESPONSIVE_MESSAGE
}

const HOST_SESSION_DETACHED_PREFIX: &str = "the host session holds no connection";

/// `SessionHeldElsewhereError`: the session path is held by another owner, typically a draining
/// generation after a handoff. Steering parks the input with `host_draining` and reattaches later.
pub const SESSION_HELD_ELSEWHERE_NAME: &str = "SessionHeldElsewhereError";
pub const SESSION_HELD_ELSEWHERE_CODE: &str = "session_path_in_use";
/// The fork RPC's held-session refusal code for a write (steer/follow-up).
pub const SESSION_HELD_RPC_CODE: &str = "session_held";

pub fn session_held_elsewhere_error(detail: &str) -> HostError {
    HostError {
        message: format!("{SESSION_HELD_ELSEWHERE_NAME}: {detail}"),
    }
}

pub fn is_session_held_elsewhere_code(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(SESSION_HELD_ELSEWHERE_CODE | SESSION_HELD_RPC_CODE)
    )
}

/// Whether a message leads with the held error's name or code as a whole `:`-delimited token (omo
/// `readErrorCode`), so a longer code sharing a prefix is not read as held.
pub fn is_session_held_elsewhere_message(message: &str) -> bool {
    let token = message.split(':').next().unwrap_or_default().trim();
    token == SESSION_HELD_ELSEWHERE_NAME || is_session_held_elsewhere_code(Some(token))
}

/// Whether a failure is the typed "held elsewhere" refusal.
pub fn is_session_held_elsewhere(error: &HostError) -> bool {
    is_session_held_elsewhere_message(&error.message)
}

/// `HostSessionDetachedError(operation)`: a session command, or an open, met a session that holds no
/// transport (detached, parked, closed or lost).
pub fn host_session_detached_error(operation: &str) -> HostError {
    HostError {
        message: format!("{HOST_SESSION_DETACHED_PREFIX} ({operation})"),
    }
}

/// Whether a failure is the typed "holds no connection" refusal.
pub fn is_host_session_detached(error: &HostError) -> bool {
    error.message.starts_with(HOST_SESSION_DETACHED_PREFIX)
}

/// `isHostSessionMissing`: the engine's typed response, including hosts that carry the code only in
/// the error string.
pub fn is_host_session_missing(error_code: Option<&str>, message: &str) -> bool {
    error_code == Some("unknown_session") || message == "unknown_session"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_session_is_read_from_the_code_or_the_bare_message() {
        assert!(is_host_session_missing(Some("unknown_session"), "gone"));
        assert!(is_host_session_missing(None, "unknown_session"));
        assert!(!is_host_session_missing(None, "unknown_session: other"));
        assert!(is_host_session_unresponsive(
            &host_session_unresponsive_error()
        ));
    }

    #[test]
    fn a_session_without_a_connection_is_told_apart_from_an_unresponsive_one() {
        let detached = host_session_detached_error("open_session");
        assert!(is_host_session_detached(&detached));
        assert!(!is_host_session_unresponsive(&detached));
        assert!(!is_host_session_detached(&host_session_unresponsive_error()));
    }

    #[test]
    fn a_session_held_elsewhere_is_told_apart_from_detached_and_unresponsive() {
        let held = session_held_elsewhere_error("session /tmp/s is held by writer");
        assert!(is_session_held_elsewhere(&held));
        assert!(!is_host_session_detached(&held));
        assert!(!is_host_session_unresponsive(&held));
        assert!(!is_session_held_elsewhere(&host_session_detached_error(
            "steer"
        )));
        assert!(is_session_held_elsewhere_code(Some("session_path_in_use")));
        assert!(is_session_held_elsewhere_code(Some("session_held")));
        assert!(!is_session_held_elsewhere_code(Some("unknown_session")));
        assert!(is_session_held_elsewhere_message(
            "session_path_in_use: session /tmp/s is held"
        ));
        assert!(is_session_held_elsewhere_message("session_held"));
        assert!(!is_session_held_elsewhere_message(
            "session_held_without_run"
        ));
        assert!(!is_session_held_elsewhere_message(
            "session_path_in_use_elsewhere: session /tmp/s"
        ));
    }
}
