//! Port of provider-error-presentation.ts.
use crate::theme::theme::{Theme, ThemeColor};
use maho_tui::{components::text::Text, tui::Component};
use serde_json::Value;
use std::sync::LazyLock;
static NON_NETWORK: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)auth|api.?key|permission|quota|credit|billing|rate.?limit|too many requests|429",
    )
    .ok()
});
static OUT_OF_CREDIT: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)credit[- ]balance|insufficient[_ -]quota|purchase credits|credits[-_ ]required|credits are required|out of credits?\b",
    )
    .unwrap_or_else(|error| panic!("invalid out-of-credit pattern: {error}"))
});
static NETWORK: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)network error|service unavailable|connection (?:error|lost|reset)|fetch failed|ECONNRESET|ECONNREFUSED|ENOTFOUND|EAI_AGAIN|socket hang up|overloaded",
    )
    .ok()
});
static STATUS_LEAD: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)^(?:Error:\s*)?(\d{3})(?:\s*(?:[:<{(]|$)|\s+status code\b|\s+(?:bad request|unauthorized|forbidden|not found|request timeout|too many requests|internal server error|bad gateway|service unavailable|gateway timeout|overloaded)\b)",
    )
    .ok()
});
static STATUS_TITLE: LazyLock<Option<regex::Regex>> =
    LazyLock::new(|| regex::Regex::new(r"(?i)<title>\s*(\d{3})\b").ok());
static STATUS_HTTP: LazyLock<Option<regex::Regex>> =
    LazyLock::new(|| regex::Regex::new(r"(?i)\bHTTP(?:/\d(?:\.\d)?)?\s+(\d{3})\b").ok());
static STATUS_JSON: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
    regex::Regex::new(r#"(?i)"(?:code|status|status_code)"\s*:\s*"?(\d{3})\b"#).ok()
});
static REASON_RATE_LIMIT: LazyLock<Option<regex::Regex>> =
    LazyLock::new(|| regex::Regex::new(r"(?i)rate.?limit|too many requests|throttl").ok());
static REASON_OVERLOADED: LazyLock<Option<regex::Regex>> =
    LazyLock::new(|| regex::Regex::new(r"(?i)overloaded").ok());
static REASON_UNAVAILABLE: LazyLock<Option<regex::Regex>> =
    LazyLock::new(|| regex::Regex::new(r"(?i)service unavailable").ok());
static REASON_NETWORK: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)network error|connection (?:error|lost|reset)|fetch failed|ECONNRESET|ECONNREFUSED|socket hang up",
    )
    .ok()
});

fn http_status(raw: &str) -> Option<u16> {
    for source in [
        STATUS_LEAD.as_ref(),
        STATUS_TITLE.as_ref(),
        STATUS_HTTP.as_ref(),
        STATUS_JSON.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(status) = source
            .captures(raw)
            .and_then(|c| c.get(1))
            .and_then(|m| m.as_str().parse::<u16>().ok())
            .filter(|s| (400..=599).contains(s))
        {
            return Some(status);
        }
    }
    None
}

fn status_phrase(status: u16) -> &'static str {
    match status {
        408 => "request timeout",
        429 => "rate limited",
        500 => "internal server error",
        502 => "bad gateway",
        503 => "service unavailable",
        504 => "gateway timeout",
        529 => "overloaded",
        s if s >= 500 => "server error",
        _ => "request failed",
    }
}

/// A few words naming why a provider request failed (`"429 rate limited"`, `"502 bad gateway"`),
/// read from the raw error text a gateway returns, so the retry status and the final notice never
/// carry the raw body (senpi#6012).
const TURN_RETRY_SUPPRESSION_PREFIX: &str = "senpi:no-turn-retry:";

pub fn provider_error_reason(error_message: Option<&str>) -> Option<String> {
    let raw = error_message.filter(|s| !s.is_empty())?;
    let raw = raw
        .strip_prefix(TURN_RETRY_SUPPRESSION_PREFIX)
        .unwrap_or(raw);
    if let Some(rest) = raw
        .strip_prefix("Provider transport went silent and timed out after ")
        .and_then(|rest| rest.strip_suffix("ms (raise transportSilenceTimeoutMs: retry.provider.transportSilenceTimeoutMs in senpi settings; 0 disables)"))
        .or_else(|| {
            raw.strip_prefix("Provider transport went silent and timed out after ")
                .and_then(|rest| rest.strip_suffix("ms"))
        })
        && let Ok(ms) = rest.trim().parse::<u64>()
    {
        return Some(format!(
            "provider silent {}",
            maho_ai::utils::retry::format_stall_duration(ms)
        ));
    }
    if let Some(status) = http_status(raw) {
        return Some(format!("{status} {}", status_phrase(status)));
    }
    if REASON_RATE_LIMIT.as_ref().is_some_and(|r| r.is_match(raw)) {
        return Some("rate limited".into());
    }
    if REASON_OVERLOADED.as_ref().is_some_and(|r| r.is_match(raw)) {
        return Some("overloaded".into());
    }
    if REASON_UNAVAILABLE.as_ref().is_some_and(|r| r.is_match(raw)) {
        return Some("service unavailable".into());
    }
    if REASON_NETWORK.as_ref().is_some_and(|r| r.is_match(raw)) {
        return Some("network error".into());
    }
    None
}
/// senpi `isRetryableProviderError`: any transient provider failure (network drop, 429, 5xx), and
/// never a hard auth/quota/billing failure.
pub fn is_retryable_provider_error(raw: Option<&str>) -> bool {
    let Some(raw) = raw.filter(|s| !s.is_empty()) else {
        return false;
    };
    is_network_provider_error(Some(raw), false)
        || maho_ai::utils::retry::is_retryable_error_message(raw)
}
pub fn is_network_provider_error(raw: Option<&str>, envelope_only: bool) -> bool {
    let Some(raw) = raw.filter(|s| !s.is_empty()) else {
        return false;
    };
    if NON_NETWORK.as_ref().is_some_and(|r| r.is_match(raw)) {
        return false;
    }
    let network = NETWORK.as_ref();
    if !envelope_only {
        return network.is_some_and(|r| r.is_match(raw));
    }
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    if value
        .get("type")
        .is_some_and(|v| v.as_str() != Some("error"))
        || value
            .get("error")
            .and_then(|v| v.get("type"))
            .and_then(Value::as_str)
            .is_none()
    {
        return false;
    }
    value
        .get("error")
        .and_then(|v| v.get("message"))
        .and_then(Value::as_str)
        .is_some_and(|m| network.is_some_and(|r| r.is_match(m)))
}
pub fn is_network_provider_message(message: &Value) -> bool {
    matches!(
        message.get("stopReason").and_then(Value::as_str),
        Some("error" | "aborted")
    ) && is_network_provider_error(message.get("errorMessage").and_then(Value::as_str), false)
}

fn excluded_from_turn_retry(
    message: &maho_ai::types::AssistantMessage,
    context_window: u64,
) -> bool {
    message
        .error_message
        .as_deref()
        .is_some_and(|error| error.starts_with(TURN_RETRY_SUPPRESSION_PREFIX))
        || message.failure_source == Some(maho_ai::types::AssistantFailureSource::Local)
        || maho_core::retry_fallback::model_config_error::is_model_config_failure(message)
        || maho_ai::utils::overflow::is_context_overflow(message, Some(context_window))
}

/// Whether a failed assistant row belongs to the quiet provider-error episode.
pub(crate) fn is_retryable_provider_message(
    message: &maho_ai::types::AssistantMessage,
    context_window: u64,
) -> bool {
    use maho_ai::types::{StopReason, UsageLimitScope};
    use maho_ai::utils::retry::{
        OAUTH_REFRESH_UNAVAILABLE_DIAGNOSTIC, is_provider_timeout_error,
        is_retryable_assistant_error,
    };

    if !matches!(message.stop_reason, StopReason::Error | StopReason::Aborted)
        || excluded_from_turn_retry(message, context_window)
    {
        return false;
    }
    if is_network_provider_error(message.error_message.as_deref(), false) {
        return true;
    }

    let Some(classified) =
        maho_core::retry_fallback::classification_text::fallback_classification_text(
            message.error_message.as_deref(),
        )
        .filter(|text| !text.is_empty())
    else {
        return false;
    };
    let normalized = if message.error_message.as_deref() == Some(classified.as_ref()) {
        None
    } else {
        let mut normalized = message.clone();
        normalized.error_message = Some(classified.into_owned());
        Some(normalized)
    };
    let failure = normalized.as_ref().unwrap_or(message);
    if excluded_from_turn_retry(failure, context_window)
        || maho_ai::utils::stop_details::is_classifier_refusal(failure)
    {
        return false;
    }
    let retryable = if failure.stop_reason == StopReason::Aborted {
        is_provider_timeout_error(failure)
    } else {
        is_retryable_assistant_error(failure)
    };
    if !retryable {
        return false;
    }
    if message.diagnostics.as_ref().is_some_and(|diagnostics| {
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.kind == OAUTH_REFRESH_UNAVAILABLE_DIAGNOSTIC)
    }) {
        return true;
    }
    if !is_retryable_provider_error(message.error_message.as_deref()) {
        return false;
    }
    let usage_limit =
        maho_core::retry_fallback::usage_limit::usage_limit_scope(message).or_else(|| {
            maho_core::retry_fallback::usage_limit::usage_limit_scope_text(
                message.error_message.as_deref(),
            )
        });
    if usage_limit == Some(UsageLimitScope::Account)
        || (usage_limit == Some(UsageLimitScope::Model)
            && message
                .error_message
                .as_deref()
                .is_some_and(|error| OUT_OF_CREDIT.is_match(error)))
    {
        return false;
    }
    maho_ai::utils::provider_failure_description::describe_provider_failure_for_user(
        message.error_message.as_deref(),
        &maho_ai::utils::retry::ProviderStallDescriptionOptions {
            model: Some(format!("{}/{}", message.provider, message.model)),
            ..Default::default()
        },
    )
    .is_none()
}

#[derive(Debug, Clone)]
pub struct ProviderFailureNotice {
    pub details: Vec<String>,
    pub expanded: bool,
    pub summary: Option<String>,
}
fn sanitize_error(raw: &str) -> String {
    let text = maho_tui::utils::strip_terminal_sequences(raw)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    text.chars()
        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        .collect::<String>()
        .split('\n')
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n")
}
impl ProviderFailureNotice {
    pub fn render(&self, width: usize, theme: &Theme, expand_key: &str) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(summary) = &self.summary {
            lines.extend(
                Text::with_padding(
                    theme.fg(
                        ThemeColor::Warning,
                        &format!("{summary} ({expand_key} for details)"),
                    ),
                    1,
                    0,
                )
                .render(width),
            );
        }
        if self.expanded {
            for raw in &self.details {
                lines.extend(
                    Text::with_padding(theme.fg(ThemeColor::Dim, &sanitize_error(raw)), 1, 0)
                        .render(width),
                );
            }
        }
        lines
    }
}
#[derive(Default)]
pub struct ProviderErrorPresentation {
    pub notices: Vec<ProviderFailureNotice>,
    current: Option<usize>,
    pending: bool,
    retry_awaiting_finish: bool,
    last_reason: Option<String>,
}
impl ProviderErrorPresentation {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn record(&mut self, raw: &str, expanded: bool) {
        self.pending = true;
        self.retry_awaiting_finish = true;
        let index = match self.current {
            Some(i) => i,
            None => {
                self.notices.push(ProviderFailureNotice {
                    details: Vec::new(),
                    expanded,
                    summary: Some("The model provider may be having trouble.".into()),
                });
                let i = self.notices.len() - 1;
                self.current = Some(i);
                i
            }
        };
        if !self.notices[index].details.iter().any(|d| d == raw) {
            self.notices[index].details.push(raw.into());
        }
        if let Some(reason) = provider_error_reason(Some(raw)) {
            self.last_reason = Some(reason);
        }
    }
    pub fn retrying(&mut self, raw: &str, expanded: bool) {
        self.record(raw, expanded);
        self.hide_summary();
    }
    pub fn set_expanded(&mut self, expanded: bool) {
        for notice in &mut self.notices {
            notice.expanded = expanded;
        }
    }
    fn hide_summary(&mut self) {
        if let Some(i) = self.current {
            self.notices[i].summary = None;
        }
    }
    pub fn clear(&mut self) {
        self.pending = false;
        self.retry_awaiting_finish = false;
        self.last_reason = None;
        self.hide_summary();
    }
    pub fn clear_transient(&mut self) {
        self.pending = false;
        self.hide_summary();
    }
    pub fn has_active_retry(&self) -> bool {
        self.pending
    }
    pub fn awaiting_retry_finish(&self) -> bool {
        self.retry_awaiting_finish
    }
    pub fn finish(&mut self, raw: Option<&str>, attempts: Option<usize>) {
        if let Some(raw) = raw.filter(|r| !r.is_empty()) {
            self.record(raw, false);
        }
        if !self.pending && !self.retry_awaiting_finish {
            return;
        }
        self.pending = false;
        self.retry_awaiting_finish = false;
        let count = attempts.map_or_else(String::new, |n| format!(" after {n} retries"));
        let reason = self
            .last_reason
            .as_deref()
            .map_or_else(String::new, |r| format!(" ({r})"));
        if let Some(i) = self.current {
            self.notices[i].summary = Some(format!(
                "The model provider could not complete the request{count}{reason}. Try again or choose another model with /model."
            ));
        }
    }
    pub fn new_turn(&mut self) {
        self.finish(None, None);
        self.current = None;
        self.last_reason = None;
    }
}

#[cfg(test)]
mod retry_episode_tests {
    use super::*;
    use maho_ai::providers::faux::{FauxAssistantMessageOptions, faux_assistant_message};
    use maho_ai::types::{
        AbortSource, AssistantErrorCause, AssistantFailureSource, AssistantMessage,
        AssistantMessageDiagnostic, AssistantStopDetails, ContentBlock, StopReason,
    };

    fn oauth_refresh_failure() -> AssistantMessage {
        let mut message = faux_assistant_message(
            Vec::<ContentBlock>::new(),
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Error),
                error_message: Some("OAuth refresh failed for fixture".into()),
                timestamp: Some(0),
                ..Default::default()
            },
        );
        message.diagnostics = Some(vec![AssistantMessageDiagnostic {
            kind: maho_ai::utils::retry::OAUTH_REFRESH_UNAVAILABLE_DIAGNOSTIC.into(),
            timestamp: 0,
            error: None,
            details: None,
        }]);
        message
    }

    #[test]
    fn oauth_refresh_diagnostic_claims_the_row_but_hard_auth_does_not() {
        let mut message = oauth_refresh_failure();
        assert!(is_retryable_provider_message(&message, 128_000));
        message.diagnostics = None;
        assert!(!is_retryable_provider_message(&message, 128_000));
    }

    #[test]
    fn ordinary_transient_errors_are_owned_but_hard_auth_is_not() {
        let mut message = oauth_refresh_failure();
        message.diagnostics = None;
        message.error_message = Some("429 Too Many Requests".into());
        assert!(is_retryable_provider_message(&message, 128_000));
        message.error_message = Some("fetch failed".into());
        assert!(is_retryable_provider_message(&message, 128_000));
        message.error_message = Some("invalid api key".into());
        assert!(!is_retryable_provider_message(&message, 128_000));
        message.error_message = Some("500 credit balance exhausted".into());
        assert!(!is_retryable_provider_message(&message, 128_000));
        message.error_cause = Some(AssistantErrorCause::UsageLimit {
            scope: maho_ai::types::UsageLimitScope::Model,
        });
        message.error_message = Some("500 out of credit".into());
        assert!(!is_retryable_provider_message(&message, 128_000));
    }

    #[test]
    fn oauth_refresh_diagnostic_respects_turn_retry_exclusions() {
        let message = oauth_refresh_failure();
        let mut excluded = message.clone();
        excluded.failure_source = Some(AssistantFailureSource::Local);
        assert!(!is_retryable_provider_message(&excluded, 128_000));

        excluded = message.clone();
        excluded.error_cause = Some(AssistantErrorCause::ModelConfig {
            model: "fixture".into(),
            pool_empty: None,
        });
        assert!(!is_retryable_provider_message(&excluded, 128_000));

        excluded = message.clone();
        excluded.error_message = Some(format!(
            "{TURN_RETRY_SUPPRESSION_PREFIX}OAuth refresh failed"
        ));
        assert!(!is_retryable_provider_message(&excluded, 128_000));

        excluded = message.clone();
        excluded.error_message = Some("OAuth refresh failed: context length exceeded".into());
        assert!(!is_retryable_provider_message(&excluded, 128_000));

        excluded = message.clone();
        excluded.stop_details = Some(AssistantStopDetails::Sensitive);
        assert!(!is_retryable_provider_message(&excluded, 128_000));

        excluded = message.clone();
        excluded.error_message = None;
        assert!(!is_retryable_provider_message(&excluded, 128_000));

        excluded = message;
        excluded.stop_reason = StopReason::Aborted;
        assert!(!is_retryable_provider_message(&excluded, 128_000));
        excluded.abort_source = Some(AbortSource::Provider);
        assert!(is_retryable_provider_message(&excluded, 128_000));
    }

    #[test]
    fn retry_lifecycle_distinguishes_transient_clear_from_episode_end() {
        let mut state = ProviderErrorPresentation::new();
        state.record("network error", false);
        assert!(state.has_active_retry());
        assert!(state.awaiting_retry_finish());
        state.clear_transient();
        assert!(!state.has_active_retry());
        assert!(state.awaiting_retry_finish());
        state.finish(None, Some(2));
        assert!(!state.awaiting_retry_finish());
        assert!(
            state.notices[0]
                .summary
                .as_deref()
                .is_some_and(|s| s.contains("after 2 retries (network error)"))
        );
    }

    #[test]
    fn a_cleared_retry_cannot_be_finished_by_a_late_idle_event() {
        let mut state = ProviderErrorPresentation::new();
        state.retrying("fixture error", false);
        state.clear();
        state.finish(None, None);
        assert!(!state.has_active_retry());
        assert!(!state.awaiting_retry_finish());
        assert!(state.notices[0].summary.is_none());
        assert_eq!(state.notices[0].details, ["fixture error"]);
    }

    #[test]
    fn extracts_short_provider_error_reasons_from_gateway_bodies() {
        assert_eq!(
            provider_error_reason(Some("429 Too Many Requests")).as_deref(),
            Some("429 rate limited")
        );
        assert_eq!(
            provider_error_reason(Some(
                "<html><head><title>502 Bad Gateway</title></head></html>"
            ))
            .as_deref(),
            Some("502 bad gateway")
        );
        assert_eq!(
            provider_error_reason(Some(r#"{"error":{"code":503,"message":"unavailable"}}"#))
                .as_deref(),
            Some("503 service unavailable")
        );
        assert_eq!(
            provider_error_reason(Some("fetch failed: ECONNRESET")).as_deref(),
            Some("network error")
        );
    }
}
