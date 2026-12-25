//! Port of senpi `packages/coding-agent/src/core/retry-fallback/session-reasons.ts` (senpi#9073).
//!
//! A session can narrow which failure reasons may switch models: a request that failed for another
//! reason stays on its model instead of spending the session's fallback chain.

use regex::Regex;
use std::sync::LazyLock;

use super::billing::is_billing_error_message;
use super::circuit_probes::is_quota_exhaustion_message;
use super::classification_text::fallback_classification_text;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionRetryReason {
    RateLimit,
    Overloaded,
    ServerError,
}

impl SessionRetryReason {
    pub const ALL: [Self; 3] = [Self::RateLimit, Self::Overloaded, Self::ServerError];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::RateLimit => "rate_limit",
            Self::Overloaded => "overloaded",
            Self::ServerError => "server_error",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "rate_limit" => Some(Self::RateLimit),
            "overloaded" => Some(Self::Overloaded),
            "server_error" => Some(Self::ServerError),
            _ => None,
        }
    }
}

/// Where an error text states its HTTP status: first, after `HTTP`, `status`, `code` or `error`, or in an
/// adapter's `API error (503)` label. The same digits elsewhere (`upstream 403`, `retry in 429 seconds`)
/// are not the status.
const STATUS: &str = r#"(?:^|\bhttp(?:/[\d.]+)?(?: error)?[ :]+|\b(?:status|code|error)(?:[ _]?code)?"?[ :=]+[("]?)"#;

static NON_RETRYABLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i){STATUS}40[123]\b|\b(?:insufficient_quota|invalid_api_key|authentication_error|content_filter)\b"
    ))
    .expect("valid regex")
});
static RATE_LIMIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i){STATUS}429\b|\b(?:too many requests|rate[ _-]?limit(?:ed|_error)?)\b"
    ))
    .expect("valid regex")
});
static OVERLOADED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\boverloaded(?:_error)?\b").expect("valid regex"));
/// An error a provider sends inside a stream has no status, only the type it gives its own 5xx.
static SERVER_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i){STATUS}5\d\d\b|\b(?:api_error|\w*server_error)\b"
    ))
    .expect("valid regex")
});

/// Restrict a switch the retry planner already proposed. Never turn a refusal into a retry.
pub fn permits_session_fallback(reasons: &[SessionRetryReason], message: Option<&str>) -> bool {
    let Some(message) = message.filter(|message| !message.is_empty()) else {
        return false;
    };
    if is_billing_error_message(Some(message)) || is_quota_exhaustion_message(Some(message)) {
        return false;
    }
    let Some(text) = fallback_classification_text(Some(message)) else {
        return false;
    };
    if NON_RETRYABLE.is_match(&text) {
        return false;
    }
    reasons.iter().any(|reason| match reason {
        SessionRetryReason::RateLimit => RATE_LIMIT.is_match(&text),
        SessionRetryReason::Overloaded => OVERLOADED.is_match(&text),
        SessionRetryReason::ServerError => SERVER_ERROR.is_match(&text),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [SessionRetryReason; 3] = SessionRetryReason::ALL;

    #[test]
    fn each_reason_admits_only_its_own_failure_class() {
        assert!(permits_session_fallback(&ALL, Some("429 rate_limit_error")));
        assert!(permits_session_fallback(
            &ALL,
            Some("503 Service Unavailable")
        ));
        assert!(permits_session_fallback(&ALL, Some("overloaded_error")));
        assert!(!permits_session_fallback(
            &ALL,
            Some("billing error: insufficient_quota")
        ));
        assert!(!permits_session_fallback(
            &ALL,
            Some("429 insufficient_quota")
        ));
        assert!(!permits_session_fallback(&ALL, Some("401 Unauthorized")));
        assert!(!permits_session_fallback(
            &[SessionRetryReason::RateLimit],
            Some("overloaded_error")
        ));
        assert!(!permits_session_fallback(&[], Some("429 rate_limit_error")));
        assert!(!permits_session_fallback(&ALL, None));
    }

    #[test]
    fn a_status_counts_only_where_the_error_states_it() {
        let server_error = [SessionRetryReason::ServerError];
        for text in [
            "500 status code (no body)",
            "HTTP/1.1 503 Service Unavailable",
            "HTTP error 502",
            "Request failed with status code 504",
            r#"OpenAI API error (503): {"error":{"message":"down"}}"#,
            r#"{"error":{"code":503,"message":"down"}}"#,
            "503 Service Unavailable: upstream 403",
            "503 Service Unavailable, retry in 401 seconds",
        ] {
            assert!(
                permits_session_fallback(&server_error, Some(text)),
                "{text}"
            );
        }
        for text in [
            "OpenAI API error (403): upstream 503",
            r#"{"error":{"code":401,"message":"server_error"}}"#,
            "the reply stopped after 503 tokens",
        ] {
            assert!(
                !permits_session_fallback(&server_error, Some(text)),
                "{text}"
            );
        }

        let rate_limit = [SessionRetryReason::RateLimit];
        for text in [
            "OpenAI API error (429): slow down",
            "[429 Too Many Requests] slow down",
        ] {
            assert!(permits_session_fallback(&rate_limit, Some(text)), "{text}");
        }
        let overloaded = "503 overloaded_error, retry in 429 seconds";
        assert!(!permits_session_fallback(&rate_limit, Some(overloaded)));
    }

    #[test]
    fn an_in_stream_server_error_is_a_server_error_unless_it_is_about_billing() {
        let server_error = [SessionRetryReason::ServerError];
        for text in [
            r#"{"type":"error","error":{"type":"api_error","message":"Internal server error"}}"#,
            r#"{"error":{"type":"server_error","message":"boom"}}"#,
            "upstream_server_error: The provider failed to complete the request.",
        ] {
            assert!(
                permits_session_fallback(&server_error, Some(text)),
                "{text}"
            );
        }
        assert!(!permits_session_fallback(
            &server_error,
            Some(
                r#"{"type":"error","error":{"type":"api_error","message":"Your credit balance is too low. Visit billing."}}"#
            )
        ));
    }

    #[test]
    fn reason_names_round_trip() {
        for reason in SessionRetryReason::ALL {
            assert_eq!(SessionRetryReason::parse(reason.as_str()), Some(reason));
        }
        assert_eq!(SessionRetryReason::parse("anything"), None);
    }
}
