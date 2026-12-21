//! Port of senpi `packages/coding-agent/src/core/retry-fallback/limit-reset.ts`.

use std::sync::LazyLock;

use maho_ai::types::{AssistantMessage, ProviderDiagnosticCategory};
use maho_ai::utils::retry_hint::{
    RetryHintInput, extract_429_retry_after_ms, parse_retry_after_ms_marker,
};

use crate::credential_pool::reset_time::usage_limit_reset_ms;

static STATUS_LEAD: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)^(?:error:\s*)?(?:http(?:/\d(?:\.\d)?)?\s+)?([45]\d{2})(?:\s*(?:[:<{(]|$)|\s+status code\b|\s+(?:bad request|unauthorized|forbidden|not found|request timeout|too many requests|internal server error|bad gateway|service unavailable|gateway timeout|overloaded)\b)",
    )
    .ok()
});

/// The wall-clock moment (epoch ms) a failed request's limit lifts, when the failure names one:
/// the adapter's structured quota/rate-limit reset first, then usage-limit reset prose or fields,
/// then a Retry-After hint. `None` when the failure names no future reset.
pub fn limit_reset_at(message: &AssistantMessage, wall_now: i64) -> Option<i64> {
    let diagnostic = message.provider_diagnostic.as_ref();
    let is_limit_diagnostic = diagnostic.is_some_and(|diagnostic| {
        matches!(
            diagnostic.category,
            ProviderDiagnosticCategory::Quota | ProviderDiagnosticCategory::RateLimit
        )
    });
    if is_limit_diagnostic
        && let Some(resets_at) = diagnostic.and_then(|diagnostic| diagnostic.resets_at)
        && resets_at > wall_now
    {
        return Some(resets_at);
    }
    // Do not misclassify a structured non-limit outage (e.g. 503 ProviderUnavailable) as a rate
    // or quota limit solely because its prose mentions "retry after ...".
    if diagnostic.is_some() && !is_limit_diagnostic {
        return None;
    }
    let text = message.error_message.as_deref().unwrap_or("");
    let hint = RetryHintInput {
        status: None,
        headers: None,
        body_text: text,
    };
    if diagnostic.is_none()
        && STATUS_LEAD
            .as_ref()
            .and_then(|pattern| pattern.captures(text))
            .and_then(|captures| captures.get(1))
            .is_some_and(|status| status.as_str() != "429")
        && super::usage_limit::usage_limit_scope_text(Some(text)).is_none()
        && extract_429_retry_after_ms(&hint, Some(wall_now)).is_none()
    {
        return None;
    }
    let status = diagnostic
        .and_then(|diagnostic| diagnostic.http_status)
        .or_else(|| is_limit_diagnostic.then_some(429));
    let reset_ms = usage_limit_reset_ms(text, wall_now)
        .or_else(|| parse_retry_after_ms_marker(text))
        .or_else(|| {
            extract_429_retry_after_ms(
                &RetryHintInput {
                    status,
                    headers: None,
                    body_text: text,
                },
                Some(wall_now),
            )
        });
    reset_ms
        .filter(|ms| *ms > 0)
        .and_then(|ms| i64::try_from(ms).ok())
        .map(|ms| wall_now.saturating_add(ms))
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::types::{ProviderDiagnostic, ProviderDiagnosticEvidence, StopReason};

    fn error_message(error: &str, diagnostic: Option<ProviderDiagnostic>) -> AssistantMessage {
        AssistantMessage {
            credential_served_recently: None,
            content: vec![],
            api: "anthropic-messages".into(),
            provider: "anthropic".into(),
            model: "claude-sonnet-4-6".into(),
            response_model: None,
            response_id: None,
            thinking_level: None,
            provider_thinking_level: None,
            diagnostics: None,
            usage: Default::default(),
            stop_reason: StopReason::Error,
            stop_details: None,
            deferred: None,
            error_message: Some(error.into()),
            error_cause: None,
            provider_diagnostic: diagnostic,
            abort_source: None,
            failure_source: None,
            raw_stop_reason: None,
            end_turn: None,
            prompt_cache_diagnostics: None,
            prompt_cache_breakpoint: None,
            timing: None,
            timestamp: 0,
        }
    }

    #[test]
    fn outage_503_with_retry_after_prose_is_not_misclassified_as_limit_reset() {
        let msg = error_message(
            "503 Service unavailable, retry after 30s",
            Some(ProviderDiagnostic {
                category: ProviderDiagnosticCategory::ProviderUnavailable,
                http_status: Some(503),
                code: None,
                evidence: ProviderDiagnosticEvidence::StructuredStatus,
                resets_at: None,
                account_pool: None,
            }),
        );
        assert_eq!(limit_reset_at(&msg, 10_000), None);

        let plain_outage = error_message("503 Service unavailable, try again in 30s", None);
        assert_eq!(limit_reset_at(&plain_outage, 10_000), None);

        let server_error = error_message("500 Internal server error, retry in 30s", None);
        assert_eq!(limit_reset_at(&server_error, 10_000), None);

        for text in [
            "503: Service unavailable, try again in 30s",
            "Error: 503 Service unavailable, retry in 30s",
            "HTTP 503: unavailable (retry-after-ms: 30000)",
            "408 Request timeout, try again in 30s",
        ] {
            assert_eq!(limit_reset_at(&error_message(text, None), 10_000), None);
        }
    }

    #[test]
    fn rate_limit_and_quota_failures_extract_future_reset_timestamps() {
        let structured = error_message(
            "Rate limited",
            Some(ProviderDiagnostic {
                category: ProviderDiagnosticCategory::Quota,
                http_status: Some(429),
                code: None,
                evidence: ProviderDiagnosticEvidence::StructuredCode,
                resets_at: Some(99_000),
                account_pool: None,
            }),
        );
        assert_eq!(limit_reset_at(&structured, 10_000), Some(99_000));

        let rate_prose = error_message("429 rate limit exceeded, try again in 30s", None);
        assert_eq!(limit_reset_at(&rate_prose, 10_000), Some(40_000));

        let gateway_limit = error_message("503: rate limit exceeded, try again in 30s", None);
        assert_eq!(limit_reset_at(&gateway_limit, 10_000), Some(40_000));

        let diag_prose = error_message(
            "Try again in 15s",
            Some(ProviderDiagnostic {
                category: ProviderDiagnosticCategory::RateLimit,
                http_status: None,
                code: None,
                evidence: ProviderDiagnosticEvidence::StructuredCode,
                resets_at: None,
                account_pool: None,
            }),
        );
        assert_eq!(limit_reset_at(&diag_prose, 10_000), Some(25_000));
    }
}
