//! Port of senpi packages/ai/src/api/google-interactions-errors.ts.
//!
//! Error responses of the Google per-user quota endpoint (`interactions:createPerUserQuota`,
//! Google AI Ultra plan), turned into messages for the user.
//!
//! The message keeps Google's own text and adds a hint where that text does not say what to do:
//! sign in again, account not eligible, monthly allowance used up, a model or feature the plan
//! does not include. A per-minute 429 is left to the shared retry rules; the monthly allowance and
//! anything outside the plan fail at once, and their wording is listed as terminal in
//! `utils/retry.rs`.
//!
//! Bodies come as a JSON object, a JSON array of `google.rpc.Status` objects, or an SSE
//! `event: error` frame.

use std::sync::LazyLock;

use regex::{Regex, RegexBuilder};
use reqwest::header::HeaderMap;
use serde_json::{Map, Value};

use crate::utils::retry::{GOOGLE_PLAN_ALLOWANCE_MARKER, GOOGLE_PLAN_RATE_LIMIT_MARKER};

/// Marker text `utils/retry.ts` treats as a permanent refusal.
pub const GOOGLE_PLAN_UNSUPPORTED_MARKER: &str = "on the Google AI Ultra plan";

const SIGN_IN_AGAIN: &str = "Run /login to sign in again.";
const NOT_ELIGIBLE: &str = "This Google account is not eligible for the Google AI Ultra plan route: a personal Google AI Ultra plan is required, or use an API key instead.";
/// Google sends a short default Retry-After (such as 30 s) when it has no reset time; only
/// longer values are a reset.
const MIN_RESET_SECONDS: f64 = 300.0;

static ALLOWANCE_MESSAGE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"reached (?:your monthly|today's) .*?(?:allowance|limit)")
        .case_insensitive(true)
        .build()
        .unwrap_or_else(|error| panic!("allowance message pattern: {error}"))
});

static PLAN_REFUSAL: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"not supported for per-user quota|(?:isn't|aren't|is not|are not) (?:supported|available) for this request",
    )
    .case_insensitive(true)
    .build()
    .unwrap_or_else(|error| panic!("plan refusal pattern: {error}"))
});

static UPGRADE_TIER: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"upgrade your tier")
        .case_insensitive(true)
        .build()
        .unwrap_or_else(|error| panic!("upgrade tier pattern: {error}"))
});

static RETRY_IN: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"retry in")
        .case_insensitive(true)
        .build()
        .unwrap_or_else(|error| panic!("retry in pattern: {error}"))
});

static INSUFFICIENT_SCOPES: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"insufficient authentication scopes")
        .case_insensitive(true)
        .build()
        .unwrap_or_else(|error| panic!("scopes pattern: {error}"))
});

static ALLOWANCE_QUOTA_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"Month|Per30Days|Week")
        .unwrap_or_else(|error| panic!("allowance quota pattern: {error}"))
});

/// Features the plan's route does not serve, named the way Google's messages and quota ids name
/// them.
static UNSUPPORTED_FEATURES: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    let feature = |name, pattern: &str| {
        (
            name,
            RegexBuilder::new(pattern)
                .case_insensitive(true)
                .build()
                .unwrap_or_else(|error| panic!("unsupported feature pattern {name}: {error}")),
        )
    };
    vec![
        feature(
            "Search grounding",
            r"search grounding|google[ _]?search|grounding",
        ),
        feature("File search", r"file[ _]?search"),
        feature(
            "Image generation",
            r"image generation|generate[ _]?images?|imagen",
        ),
        feature(
            "Text-to-speech",
            r"text[ -]to[ -]speech|\btts\b|speech generation",
        ),
    ]
});

/// gRPC status names Google uses in error envelopes, for streamed errors that carry no HTTP
/// status code.
const RPC_STATUS_CODES: &[(&str, u16)] = &[
    ("INVALID_ARGUMENT", 400),
    ("FAILED_PRECONDITION", 400),
    ("UNAUTHENTICATED", 401),
    ("PERMISSION_DENIED", 403),
    ("NOT_FOUND", 404),
    ("RESOURCE_EXHAUSTED", 429),
    ("UNAVAILABLE", 503),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleInteractionsError {
    pub message: String,
    /// Fail at once instead of going through the shared retry rules.
    pub is_final: bool,
}

/// Input of one non-2xx response classification.
#[derive(Debug, Clone, Copy)]
pub struct GoogleInteractionsErrorInput<'a> {
    pub status: u16,
    pub headers: Option<&'a HeaderMap>,
    pub body: &'a str,
    pub model_id: &'a str,
}

#[derive(Debug, Clone, PartialEq)]
struct ErrorBody {
    message: String,
    /// `ErrorInfo.reason`, e.g. `ACCESS_TOKEN_SCOPE_INSUFFICIENT`.
    reason: Option<String>,
    /// The `QuotaFailure` violation: the monthly or daily one when present, else the first.
    quota: Option<Quota>,
}

#[derive(Debug, Clone, PartialEq)]
struct Quota {
    allowance: bool,
    limit: Option<f64>,
}

/// Classify an `error` event of the SSE stream (sent after a 200) exactly like the matching HTTP
/// failure.
pub fn classify_google_interactions_stream_error(
    error: Option<&Value>,
    model_id: &str,
) -> GoogleInteractionsError {
    let status = stream_error_status(error);
    let body = stream_error_envelope(error).to_string();
    classify_google_interactions_error(GoogleInteractionsErrorInput {
        status,
        headers: None,
        body: &body,
        model_id,
    })
}

/// Classify a non-2xx response: Google's message plus a hint, and whether it must not be retried.
pub fn classify_google_interactions_error(
    input: GoogleInteractionsErrorInput<'_>,
) -> GoogleInteractionsError {
    let GoogleInteractionsErrorInput {
        status,
        headers,
        body,
        model_id,
    } = input;
    let error = parse_error_body(body);
    let message = |hint: Option<&str>| message_with_hint(status, &error.message, hint);

    if let Some(feature) = unsupported_feature(status, &error) {
        return GoogleInteractionsError {
            message: message(Some(&format!(
                "{feature} is not supported {GOOGLE_PLAN_UNSUPPORTED_MARKER}."
            ))),
            is_final: true,
        };
    }

    if status == 429 {
        let wait = retry_after_seconds(headers).filter(|wait| *wait >= 0.0);
        let upgrade_only = UPGRADE_TIER.is_match(&error.message)
            && !RETRY_IN.is_match(&error.message)
            && wait.is_none();
        let allowance = ALLOWANCE_MESSAGE.is_match(&error.message);
        let limit_is_zero = error
            .quota
            .as_ref()
            .and_then(|quota| quota.limit)
            .is_some_and(|limit| limit == 0.0);
        // A zero limit is Google's answer for a model outside the plan, not a used-up allowance.
        if !allowance && (limit_is_zero || upgrade_only) {
            return GoogleInteractionsError {
                message: message(Some(&not_on_plan(model_id))),
                is_final: true,
            };
        }
        let quota_allowance = error.quota.as_ref().is_some_and(|quota| quota.allowance);
        let reset_wait = wait.filter(|wait| *wait >= MIN_RESET_SECONDS);
        if allowance || quota_allowance || reset_wait.is_some() {
            let resets = reset_wait
                .map(|wait| format!(" Resets in {}.", format_duration(wait)))
                .unwrap_or_default();
            let hint =
                format!("{GOOGLE_PLAN_ALLOWANCE_MARKER}.{resets} Use an API key until then.");
            // All plan models share one allowance, so switching model does not help.
            return GoogleInteractionsError {
                message: message(Some(&hint)),
                is_final: true,
            };
        }
        // Google words a burst limit as "Quota exceeded ...PerMinute"; the marker keeps it
        // retryable (utils/retry.rs).
        let hint = format!("{GOOGLE_PLAN_RATE_LIMIT_MARKER}; retrying shortly.");
        return GoogleInteractionsError {
            message: message(Some(&hint)),
            is_final: false,
        };
    }
    if status == 400 && PLAN_REFUSAL.is_match(&error.message) {
        return GoogleInteractionsError {
            message: message(Some(&not_on_plan(model_id))),
            is_final: true,
        };
    }
    if status == 401 {
        return GoogleInteractionsError {
            message: message(Some(SIGN_IN_AGAIN)),
            is_final: true,
        };
    }
    if status == 403
        && (error.reason.as_deref() == Some("ACCESS_TOKEN_SCOPE_INSUFFICIENT")
            || INSUFFICIENT_SCOPES.is_match(&error.message))
    {
        return GoogleInteractionsError {
            message: message(Some(SIGN_IN_AGAIN)),
            is_final: true,
        };
    }
    if status == 402 || status == 403 {
        return GoogleInteractionsError {
            message: message(Some(NOT_ELIGIBLE)),
            is_final: true,
        };
    }
    GoogleInteractionsError {
        message: message(None),
        is_final: false,
    }
}

fn unsupported_feature(status: u16, error: &ErrorBody) -> Option<&'static str> {
    let refused = status == 400
        || status == 403
        || (status == 429
            && (error
                .quota
                .as_ref()
                .and_then(|quota| quota.limit)
                .is_some_and(|limit| limit == 0.0)
                || UPGRADE_TIER.is_match(&error.message)));
    if !refused {
        return None;
    }
    UNSUPPORTED_FEATURES
        .iter()
        .find(|(_, pattern)| pattern.is_match(&error.message))
        .map(|(name, _)| *name)
}

fn not_on_plan(model_id: &str) -> String {
    format!("{model_id} is not available {GOOGLE_PLAN_UNSUPPORTED_MARKER}. Choose another model.")
}

fn message_with_hint(status: u16, error_message: &str, hint: Option<&str>) -> String {
    let status = status.to_string();
    let mut parts = vec![status];
    if !error_message.is_empty() {
        parts.push(error_message.to_owned());
    }
    if let Some(hint) = hint.filter(|hint| !hint.is_empty()) {
        parts.push(hint.to_owned());
    }
    parts.join(" ")
}

/// `"12d 4h"`, `"5h 18m"` or `"7m"` for a number of seconds, rounded up to whole minutes.
fn format_duration(seconds: f64) -> String {
    let total_minutes = (seconds / 60.0).ceil();
    let days = (total_minutes / 1440.0).floor();
    let hours = ((total_minutes % 1440.0) / 60.0).floor();
    let minutes = total_minutes % 60.0;
    if days > 0.0 {
        format!("{}d {}h", days as u64, hours as u64)
    } else if hours > 0.0 {
        format!("{}h {}m", hours as u64, minutes as u64)
    } else {
        format!("{}m", minutes as u64)
    }
}

fn retry_after_seconds(headers: Option<&HeaderMap>) -> Option<f64> {
    let raw = headers?.get("retry-after")?.to_str().ok()?;
    let trimmed = crate::utils::js::trim(raw);
    if trimmed.is_empty() {
        return Some(0.0);
    }
    let value = trimmed.parse::<f64>().ok()?;
    value.is_finite().then_some(value)
}

/// Message, `ErrorInfo.reason` and the quota violation from any of the three body shapes; else the
/// raw text.
fn parse_error_body(body: &str) -> ErrorBody {
    let trimmed = crate::utils::js::trim(body);
    let raw = ErrorBody {
        message: trimmed.to_owned(),
        reason: None,
        quota: None,
    };
    let json_text = if trimmed.starts_with('[') || trimmed.starts_with('{') {
        Some(trimmed)
    } else {
        trimmed
            .split('\n')
            .find(|line| line.starts_with("data:"))
            .map(|line| crate::utils::js::trim(&line[5..]))
    };
    let Some(parsed) = json_text.and_then(|text| serde_json::from_str::<Value>(text).ok()) else {
        return raw;
    };
    let first = match &parsed {
        Value::Array(items) => items.first(),
        other => Some(other),
    };
    let Some(error) = first.and_then(|first| first.get("error")) else {
        return raw;
    };
    let Some(Value::String(message)) = error.get("message") else {
        return raw;
    };
    let details = error
        .get("details")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let reason = details
        .iter()
        .find(|detail| detail_type_ends_with(detail, "google.rpc.ErrorInfo"))
        .and_then(|detail| detail.get("reason"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let violations = details
        .iter()
        .find(|detail| detail_type_ends_with(detail, "google.rpc.QuotaFailure"))
        .and_then(|detail| detail.get("violations"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let violation = violations
        .iter()
        .find(|violation| is_allowance(violation))
        .or_else(|| violations.first());
    let quota = violation.map(|violation| Quota {
        allowance: is_allowance(violation),
        limit: quota_limit(violation),
    });
    ErrorBody {
        message: message.clone(),
        reason,
        quota,
    }
}

fn detail_type_ends_with(detail: &Value, suffix: &str) -> bool {
    detail
        .get("@type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.ends_with(suffix))
}

fn is_allowance(violation: &Value) -> bool {
    violation
        .get("quotaId")
        .and_then(Value::as_str)
        .is_some_and(|quota_id| ALLOWANCE_QUOTA_ID.is_match(quota_id))
}

fn quota_limit(violation: &Value) -> Option<f64> {
    let value = violation.get("quotaValue")?;
    let limit = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => {
            let trimmed = crate::utils::js::trim(text);
            if trimmed.is_empty() {
                None
            } else {
                trimmed.parse::<f64>().ok()
            }
        }
        _ => None,
    };
    limit.filter(|limit| limit.is_finite())
}

fn stream_error_status(error: Option<&Value>) -> u16 {
    let Some(error) = error else {
        return 500;
    };
    if let Some(code) = error.get("code").and_then(Value::as_f64)
        && code.is_finite()
        && code >= 0.0
    {
        return code.min(f64::from(u16::MAX)) as u16;
    }
    if let Some(status) = error.get("status").and_then(Value::as_str)
        && let Some((_, code)) = RPC_STATUS_CODES.iter().find(|(name, _)| *name == status)
    {
        return *code;
    }
    500
}

fn stream_error_envelope(error: Option<&Value>) -> Value {
    let mut entry = Map::new();
    entry.insert(
        "message".to_owned(),
        Value::String("Google stream error".to_owned()),
    );
    if let Some(Value::Object(fields)) = error {
        for (key, value) in fields {
            entry.insert(key.clone(), value.clone());
        }
    }
    let mut body = Map::new();
    body.insert("error".to_owned(), Value::Object(entry));
    Value::Object(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::retry::{ErrorMessageClass, classify_error_message};
    use serde_json::json;

    #[test]
    fn per_minute_and_monthly_stream_errors_have_different_retry_outcomes() {
        for (error, is_final, class) in [
            (
                json!({"status": "RESOURCE_EXHAUSTED", "message":
                    "Quota exceeded for quota metric GenerateRequestsPerMinute. Please retry in 5s."}),
                false,
                ErrorMessageClass::Retryable,
            ),
            (
                json!({"code": 429, "message":
                    "You've reached your monthly Google AI Ultra allowance in third-party apps."}),
                true,
                ErrorMessageClass::NonRetryable,
            ),
        ] {
            let result = classify_google_interactions_stream_error(Some(&error), "model");
            assert_eq!(result.is_final, is_final);
            assert_eq!(classify_error_message(&result.message), class);
        }
    }

    #[test]
    fn http_errors_distinguish_unsupported_features_and_account_access() {
        for (status, body, expected) in [
            (
                400,
                "Search grounding is not supported for per-user quota requests.",
                "Search grounding",
            ),
            (
                403,
                "File search is not available for this request.",
                "File search",
            ),
            (403, "The caller does not have permission", "not eligible"),
            (
                401,
                "Request had invalid authentication credentials.",
                "Run /login",
            ),
        ] {
            let body = json!({"error": {"message": body}}).to_string();
            let result = classify_google_interactions_error(GoogleInteractionsErrorInput {
                status,
                headers: None,
                body: &body,
                model_id: "model",
            });
            assert!(result.is_final);
            assert!(result.message.contains(expected), "{}", result.message);
        }
    }

    #[test]
    fn long_retry_after_and_monthly_quota_id_are_final_allowances() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", "864000".parse().unwrap());
        let result = classify_google_interactions_error(GoogleInteractionsErrorInput {
            status: 429,
            headers: Some(&headers),
            body: r#"{"error":{"message":"Resource exhausted"}}"#,
            model_id: "model",
        });
        assert!(result.is_final);
        assert!(result.message.contains(GOOGLE_PLAN_ALLOWANCE_MARKER));
        assert!(result.message.contains("10d 0h"));

        let body = json!({"error": {"message": "Quota exceeded", "details": [{
            "@type": "type.googleapis.com/google.rpc.QuotaFailure",
            "violations": [{"quotaId": "GenerateRequestsPerMonth", "quotaValue": "60"}]
        }]}})
        .to_string();
        let result = classify_google_interactions_error(GoogleInteractionsErrorInput {
            status: 429,
            headers: None,
            body: &body,
            model_id: "model",
        });
        assert!(result.is_final);
        assert!(result.message.contains(GOOGLE_PLAN_ALLOWANCE_MARKER));
    }
}
