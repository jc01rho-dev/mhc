//! coding-agent/src/core/usage-limit-reset-marker.ts.
//!
//! One machine-written stderr line through which a print-mode run tells its parent when a usage
//! limit it hit resets (senpi#8793): the out-of-process schedule runner reads it to pause a
//! recurring job until then. Written only from the adapter's structured diagnostic, never from
//! message text.
use maho_ai::types::{AssistantMessage, ProviderDiagnosticCategory};

const MARKER: &str = "senpi:usage-limit-resets-at";
const MARKER_LINE: &str = r"(?m)^\[senpi:usage-limit-resets-at (\d{13,})\]$";

/// The reset (epoch ms) of a failed turn that ended on a usage limit, when the provider named one
/// in the future.
pub fn usage_limit_resets_at(message: &AssistantMessage, now_ms: u64) -> Option<u64> {
    let diagnostic = message.provider_diagnostic.as_ref()?;
    if diagnostic.category != ProviderDiagnosticCategory::Quota {
        return None;
    }
    let resets_at = u64::try_from(diagnostic.resets_at?).ok()?;
    (resets_at > now_ms).then_some(resets_at)
}

pub fn format_usage_limit_reset_marker(resets_at: u64) -> String {
    format!("[{MARKER} {resets_at}]")
}

/// The reset a marker line in `text` names, and `text` without that line.
pub struct TakenResetMarker {
    pub resets_at: Option<u64>,
    pub rest: String,
}

pub fn take_usage_limit_reset_marker(text: &str) -> TakenResetMarker {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static BLANK_LINES: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        regex::Regex::new(MARKER_LINE)
            .unwrap_or_else(|error| panic!("invalid static marker regex: {error}"))
    });
    let Some(captures) = pattern.captures_iter(text).last() else {
        return TakenResetMarker {
            resets_at: None,
            rest: text.to_owned(),
        };
    };
    let Some(found) = captures.get(0) else {
        return TakenResetMarker {
            resets_at: None,
            rest: text.to_owned(),
        };
    };
    let digits = captures.get(1).map_or("", |digits| digits.as_str());
    let rest = format!("{}{}", &text[..found.start()], &text[found.end()..]);
    let blank = BLANK_LINES.get_or_init(|| {
        regex::Regex::new(r"\n{2,}")
            .unwrap_or_else(|error| panic!("invalid static blank-line regex: {error}"))
    });
    TakenResetMarker {
        resets_at: digits.parse().ok(),
        rest: blank.replace_all(&rest, "\n").trim().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_790_000_000_000;
    const RESET: u64 = T0 + 3_600_000;

    fn message(category: ProviderDiagnosticCategory, resets_at: Option<i64>) -> AssistantMessage {
        serde_json::from_value(serde_json::json!({
            "role": "assistant",
            "content": [],
            "api": "openai-completions",
            "provider": "faux",
            "model": "faux-1",
            "usage": {"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
            "stopReason": "error",
            "errorMessage": "usage limit",
            "timestamp": 0,
            "providerDiagnostic": {
                "category": category.as_str(),
                "evidence": "structured_code",
                "resetsAt": resets_at,
            },
        }))
        .expect("assistant message")
    }

    #[test]
    fn reads_the_reset_only_from_a_quota_diagnostic_in_the_future() {
        let quota = message(ProviderDiagnosticCategory::Quota, Some(RESET as i64));
        assert_eq!(usage_limit_resets_at(&quota, T0), Some(RESET));
        assert_eq!(usage_limit_resets_at(&quota, RESET + 1), None);
        let rate_limit = message(ProviderDiagnosticCategory::RateLimit, Some(RESET as i64));
        assert_eq!(usage_limit_resets_at(&rate_limit, T0), None);
        let no_reset = message(ProviderDiagnosticCategory::Quota, None);
        assert_eq!(usage_limit_resets_at(&no_reset, T0), None);
        let taken = take_usage_limit_reset_marker(&format!(
            "Usage limit reached\n{}",
            format_usage_limit_reset_marker(RESET)
        ));
        assert_eq!(taken.resets_at, Some(RESET));
        assert_eq!(taken.rest, "Usage limit reached");
    }

    #[test]
    fn a_text_without_a_marker_is_returned_unchanged() {
        let taken = take_usage_limit_reset_marker("Usage limit reached");
        assert_eq!(taken.resets_at, None);
        assert_eq!(taken.rest, "Usage limit reached");
    }

    #[test]
    fn the_last_marker_line_wins_when_earlier_stderr_contains_marker_shaped_text() {
        let earlier = RESET - 60_000;
        let text = format!(
            "{}\nUsage limit reached\n{}",
            format_usage_limit_reset_marker(earlier),
            format_usage_limit_reset_marker(RESET)
        );
        let taken = take_usage_limit_reset_marker(&text);
        assert_eq!(taken.resets_at, Some(RESET));
        assert_eq!(
            taken.rest,
            format!(
                "{}\nUsage limit reached",
                format_usage_limit_reset_marker(earlier)
            )
        );
    }
}
