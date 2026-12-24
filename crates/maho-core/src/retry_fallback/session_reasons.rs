//! Port of senpi `packages/coding-agent/src/core/retry-fallback/session-reasons.ts` (senpi#9073).
//!
//! A session can narrow which failure reasons may switch models: a request that failed for another
//! reason stays on its model instead of spending the session's fallback chain.

use regex::Regex;
use std::sync::OnceLock;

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
    static NON_RETRYABLE: OnceLock<Regex> = OnceLock::new();
    let non_retryable = NON_RETRYABLE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:40[123]|insufficient_quota|invalid_api_key|authentication_error|content_filter)\b",
        )
        .expect("valid regex")
    });
    if non_retryable.is_match(&text) {
        return false;
    }
    static RATE_LIMIT: OnceLock<Regex> = OnceLock::new();
    let rate_limit = RATE_LIMIT.get_or_init(|| {
        Regex::new(r"(?i)\b(?:429|rate[ _-]?limit(?:ed|_error)?)\b").expect("valid regex")
    });
    static OVERLOADED: OnceLock<Regex> = OnceLock::new();
    let overloaded = OVERLOADED
        .get_or_init(|| Regex::new(r"(?i)\boverloaded(?:_error)?\b").expect("valid regex"));
    static SERVER_ERROR: OnceLock<Regex> = OnceLock::new();
    let server_error = SERVER_ERROR
        .get_or_init(|| Regex::new(r"(?i)^(?:http(?: error)?[ :]+)?5\d\d\b").expect("valid regex"));
    (reasons.contains(&SessionRetryReason::RateLimit) && rate_limit.is_match(&text))
        || (reasons.contains(&SessionRetryReason::Overloaded) && overloaded.is_match(&text))
        || (reasons.contains(&SessionRetryReason::ServerError) && server_error.is_match(&text))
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
    fn reason_names_round_trip() {
        for reason in SessionRetryReason::ALL {
            assert_eq!(SessionRetryReason::parse(reason.as_str()), Some(reason));
        }
        assert_eq!(SessionRetryReason::parse("anything"), None);
    }
}
