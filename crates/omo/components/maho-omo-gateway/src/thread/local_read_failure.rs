//! Classifying a failed local transcript read into the thread tool failure the caller sees.
//!
//! Upstream counterpart: `thread/local-read-failure.ts` (`transcriptTooLarge`, `localReadFailure`,
//! `largeTranscript`; #16630) and the `host_not_answering` timeout code of #16631. The failure names the
//! next action: a size refusal asks for a smaller read, a busy or retired host for a retry or its
//! successor, and any other transport failure keeps the socket code it carried.

use std::io::ErrorKind;
use std::path::Path;

use serde_json::json;

use super::errors::ThreadToolFailure;
use super::operation_errors::thread_operation_failure;

/// The most transcript bytes one bounded live read may take.
pub const MAX_TRANSCRIPT_BYTES: u64 = 4 * 1024 * 1024;

/// The one host timeout message: a host on this device that took the connection and did not answer within the call's
/// budget (senpi-task `socket-client.ts`, read by its message as upstream `isHostTimeout` does).
const HOST_TIMEOUT_MESSAGE: &str = "thread RPC request timed out";

/// The one connection message: the host socket closed before the response frame arrived.
const CONNECTION_CLOSED_MESSAGE: &str = "thread RPC connection closed before the response arrived";

/// The prefix an encoded transport failure carries ahead of its code (`local_read_failure:<code>:<message>`).
const ENCODED_PREFIX: &str = "local_read_failure:";

/// A transcript larger than the bounded live read window: `message_too_large`, pointing at the smaller read.
pub fn transcript_too_large() -> ThreadToolFailure {
    thread_operation_failure(
        "message_too_large",
        "The transcript exceeds the bounded live read window.",
        "Retry with a smaller limit or inspect the session file.",
        Some(json!({ "reason": "transcript_too_large" })),
    )
}

/// Whether an error message is the host's request timeout.
pub fn is_host_timeout(message: &str) -> bool {
    message == HOST_TIMEOUT_MESSAGE
}

/// The failure a local `thread_read` answers with, given the error code it carried (when any) and its message.
///
/// Upstream `localReadFailure`: a size code is `transcript_too_large`; a busy host is `overloaded`; a retired session is
/// `target_retired`; every other failure is `device_unavailable` with a `reason` naming the cause it kept.
pub fn local_read_failure(code: Option<&str>, message: &str) -> ThreadToolFailure {
    if matches!(
        code,
        Some("response_too_large" | "record_too_large" | "message_too_long")
    ) {
        return transcript_too_large();
    }
    if matches!(code, Some("host_busy" | "overloaded")) {
        return thread_operation_failure(
            "overloaded",
            "The thread host is busy.",
            "Retry after a short wait.",
            Some(json!({ "reason": "host_busy" })),
        );
    }
    if matches!(code, Some("target_retired" | "session_retired")) {
        return thread_operation_failure(
            "target_retired",
            "The session was retired.",
            "Read its successor instead.",
            Some(json!({ "reason": "target_retired" })),
        );
    }
    let reason = if is_host_timeout(message)
        || matches!(
            code,
            Some("ETIMEDOUT" | "request_timeout" | "host_not_answering")
        ) {
        "request_timeout"
    } else if message.contains(CONNECTION_CLOSED_MESSAGE) {
        "connection_closed"
    } else if let Some(socket) = code
        && matches!(
            socket,
            "ECONNRESET" | "ECONNREFUSED" | "EPIPE" | "ENOTCONN" | "ENOENT"
        )
    {
        socket
    } else if matches!(code, Some("unknown_session" | "not_found")) {
        "unknown_session"
    } else {
        "host_read_failed"
    };
    thread_operation_failure(
        "device_unavailable",
        "The thread host could not answer the transcript read.",
        "Check thread_list (tool.thread_list() in an eval cell) and retry when the host is ready.",
        Some(json!({ "reason": reason })),
    )
}

/// [`local_read_failure`] for an encoded transport failure string: `local_read_failure:<code>:<message>` carries both
/// the code and the message, `<code>:<message>` only the code (`code` is absent when the head is not an identifier), and
/// any other string is the message alone.
pub fn local_read_failure_from_transport(error: &str) -> ThreadToolFailure {
    if let Some(encoded) = error.strip_prefix(ENCODED_PREFIX) {
        let (code, message) = encoded.split_once(':').unwrap_or((encoded, ""));
        return local_read_failure(Some(code), message);
    }
    match error.split_once(':') {
        Some((code, message)) if is_transport_code(code) => local_read_failure(Some(code), message),
        _ => local_read_failure(None, error),
    }
}

/// Whether `head` can be a transport error code ahead of a `:`-separated message: a non-empty identifier of letters,
/// digits and underscores, never a sentence fragment or a path.
fn is_transport_code(head: &str) -> bool {
    !head.is_empty()
        && head
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Whether a session file is too large for a legacy whole-file read (upstream `largeTranscript`): no path or a missing
/// file is never large, any other metadata failure is the error `stat` threw.
pub fn large_transcript(path: Option<&Path>) -> Result<bool, std::io::Error> {
    let Some(path) = path else {
        return Ok(false);
    };
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len() > MAX_TRANSCRIPT_BYTES),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(failure: &ThreadToolFailure) -> &str {
        failure.details.as_ref().expect("details")["reason"]
            .as_str()
            .expect("reason string")
    }

    #[test]
    fn transcript_too_large_is_a_size_refusal() {
        let failure = transcript_too_large();
        assert_eq!(failure.code.as_str(), "message_too_large");
        assert_eq!(
            failure.message,
            "The transcript exceeds the bounded live read window."
        );
        assert_eq!(
            failure.next_action,
            "Retry with a smaller limit or inspect the session file."
        );
        assert_eq!(reason(&failure), "transcript_too_large");
    }

    #[test]
    fn size_codes_are_the_transcript_refusal() {
        for code in ["response_too_large", "record_too_large", "message_too_long"] {
            assert_eq!(local_read_failure(Some(code), ""), transcript_too_large());
        }
    }

    #[test]
    fn a_busy_host_is_overloaded() {
        for code in ["host_busy", "overloaded"] {
            let failure = local_read_failure(Some(code), "busy");
            assert_eq!(failure.code.as_str(), "overloaded");
            assert_eq!(failure.message, "The thread host is busy.");
            assert_eq!(failure.next_action, "Retry after a short wait.");
            assert_eq!(reason(&failure), "host_busy");
        }
    }

    #[test]
    fn a_retired_session_is_target_retired() {
        for code in ["target_retired", "session_retired"] {
            let failure = local_read_failure(Some(code), "");
            assert_eq!(failure.code.as_str(), "target_retired");
            assert_eq!(failure.message, "The session was retired.");
            assert_eq!(failure.next_action, "Read its successor instead.");
            assert_eq!(reason(&failure), "target_retired");
        }
    }

    #[test]
    fn local_read_timeouts_retain_request_timeout() {
        let timeout = local_read_failure(None, "thread RPC request timed out");
        assert_eq!(timeout.code.as_str(), "device_unavailable");
        assert_eq!(reason(&timeout), "request_timeout");
        for code in ["ETIMEDOUT", "request_timeout", "host_not_answering"] {
            assert_eq!(
                reason(&local_read_failure(Some(code), "")),
                "request_timeout"
            );
        }
    }

    #[test]
    fn a_socket_drop_before_the_response_is_connection_closed() {
        let failure = local_read_failure(
            None,
            "thread RPC connection closed before the response arrived",
        );
        assert_eq!(failure.code.as_str(), "device_unavailable");
        assert_eq!(reason(&failure), "connection_closed");
    }

    #[test]
    fn socket_codes_remain_classified() {
        for code in ["ECONNRESET", "ECONNREFUSED", "EPIPE", "ENOTCONN", "ENOENT"] {
            let failure = local_read_failure(Some(code), "");
            assert_eq!(failure.code.as_str(), "device_unavailable");
            assert_eq!(reason(&failure), code);
        }
    }

    #[test]
    fn unknown_session_codes_are_unknown_session() {
        for code in ["unknown_session", "not_found"] {
            assert_eq!(
                reason(&local_read_failure(Some(code), "")),
                "unknown_session"
            );
        }
    }

    #[test]
    fn any_other_failure_is_host_read_failed() {
        let failure = local_read_failure(None, "boom");
        assert_eq!(failure.code.as_str(), "device_unavailable");
        assert_eq!(
            failure.message,
            "The thread host could not answer the transcript read."
        );
        assert_eq!(
            failure.next_action,
            "Check thread_list (tool.thread_list() in an eval cell) and retry when the host is ready."
        );
        assert_eq!(reason(&failure), "host_read_failed");
        assert_eq!(
            reason(&local_read_failure(Some("something_else"), "")),
            "host_read_failed"
        );
    }

    #[test]
    fn encoded_transport_errors_keep_their_code_and_message() {
        let encoded = local_read_failure_from_transport("local_read_failure:ECONNRESET:reset");
        assert_eq!(encoded.code.as_str(), "device_unavailable");
        assert_eq!(reason(&encoded), "ECONNRESET");
        let bare = local_read_failure_from_transport("host_not_answering:");
        assert_eq!(reason(&bare), "request_timeout");
        let timeout = local_read_failure_from_transport("thread RPC request timed out");
        assert_eq!(reason(&timeout), "request_timeout");
        let closed = local_read_failure_from_transport(
            "local_read_failure:ECONNRESET:thread RPC connection closed before the response arrived",
        );
        assert_eq!(reason(&closed), "connection_closed");
        let retired = local_read_failure_from_transport("local_read_failure:session_retired:");
        assert_eq!(retired.code.as_str(), "target_retired");
        assert_eq!(reason(&retired), "target_retired");
    }

    #[test]
    fn large_transcript_checks_the_file_size() {
        assert!(!large_transcript(None).expect("no path is never large"));
        let dir = tempfile::tempdir().expect("temp dir");
        assert!(
            !large_transcript(Some(&dir.path().join("missing.jsonl")))
                .expect("missing is not large")
        );
        let small = dir.path().join("small.jsonl");
        std::fs::write(&small, b"{}").expect("write small");
        assert!(!large_transcript(Some(&small)).expect("small is not large"));
        let at_limit = dir.path().join("at-limit.jsonl");
        let file = std::fs::File::create(&at_limit).expect("create at-limit");
        file.set_len(MAX_TRANSCRIPT_BYTES).expect("set len");
        assert!(!large_transcript(Some(&at_limit)).expect("at the limit is not large"));
        let large = dir.path().join("large.jsonl");
        let file = std::fs::File::create(&large).expect("create large");
        file.set_len(MAX_TRANSCRIPT_BYTES + 1).expect("set len");
        assert!(large_transcript(Some(&large)).expect("over the limit is large"));
    }
}
