//! Port of senpi packages/ai/src/api/google-interactions-errors.ts.
//!
//! Error responses of the Google per-user quota endpoint (`interactions:createPerUserQuota`,
//! Google AI Ultra plan), turned into messages for the user.
//!
//! The message keeps Google's own text and adds a hint where that text does not say what to do:
//! sign in again, account not eligible, monthly allowance used up, a model or feature the plan
//! does not include. A per-minute 429 is left to the shared retry rules; the monthly allowance
//! and anything outside the plan fail at once, and their wording is listed as terminal in
//! `utils/retry.rs`.
//!
//! Bodies come as a JSON object, a JSON array of `google.rpc.Status` objects, or an SSE
//! `event: error` frame.

use regex::{Regex, RegexBuilder};
use serde_json::{Map, Value, json};
use std::sync::LazyLock;

use crate::utils::retry::GOOGLE_PLAN_RATE_LIMIT_MARKER;

pub struct GoogleInteractionsError {
    pub message: String,
    /// Fail at once instead of going through the shared retry rules.
    pub is_final: bool,
}

struct ErrorBody {
    message: String,
    /// `ErrorInfo.reason`, e.g. `ACCESS_TOKEN_SCOPE_INSUFFICIENT`.
    reason: Option<String>,
    /// The `QuotaFailure` violation: the monthly or daily one when present, else the first.
    quota: Option<QuotaViolation>,
}

struct QuotaViolation {
    allowance: bool,
    limit: Option<f64>,
}

const SIGN_IN_AGAIN: &str = "Run /login to sign in again.";
const NOT_ELIGIBLE: &str = "This Google account is not eligible for the Google AI Ultra plan route: a personal Google AI Ultra plan is required, or use an API key instead.";
// Google sends a short default Retry-After (such as 30 s) when it has no reset time; only longer
// values are a reset.
const MIN_RESET_SECONDS: f64 = 300.0;
/// Marker text `utils/retry.ts` treats as quota exhaustion.
pub const GOOGLE_PLAN_ALLOWANCE_MARKER: &str = "Monthly Google AI Ultra plan allowance reached";
/// Marker text `utils/retry.ts` treats as a permanent refusal.
pub const GOOGLE_PLAN_UNSUPPORTED_MARKER: &str = "on the Google AI Ultra plan";

// Google's allowance text, e.g. "You've reached your monthly Google AI Ultra allowance in third-party apps."
static ALLOWANCE_MESSAGE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"reached (?:your monthly|today's) .*?(?:allowance|limit)")
        .case_insensitive(true)
        .build()
        .unwrap_or_else(|error| panic!("allowance pattern: {error}"))
});

static PLAN_REFUSAL: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"not supported for per-user quota|(?:isn't|aren't|is not|are not) (?:supported|available) for this request")
        .case_insensitive(true)
        .build()
        .unwrap_or_else(|error| panic!("plan refusal pattern: {error}"))
});

static UPGRADE_TIER: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new("upgrade your tier")
        .case_insensitive(true)
        .build()
        .unwrap_or_else(|error| panic!("upgrade tier pattern: {error}"))
});

static RETRY_IN: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new("retry in")
        .case_insensitive(true)
        .build()
        .unwrap_or_else(|error| panic!("retry-in pattern: {error}"))
});

static INSUFFICIENT_SCOPES: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new("insufficient authentication scopes")
        .case_insensitive(true)
        .build()
        .unwrap_or_else(|error| panic!("insufficient scopes pattern: {error}"))
});

/// Features the plan's route does not serve, named the way Google's messages and quota ids name
/// them.
struct UnsupportedFeature {
    name: &'static str,
    pattern: LazyLock<Regex>,
}
fn feature(name: &'static str, pattern: &str) -> UnsupportedFeature {
    let pattern = pattern.to_owned();
    UnsupportedFeature {
        name,
        pattern: LazyLock::new(move || {
            RegexBuilder::new(&pattern)
                .case_insensitive(true)
                .build()
                .unwrap_or_else(|error| panic!("unsupported feature pattern: {error}"))
        }),
    }
}

static UNSUPPORTED_FEATURES: LazyLock<[UnsupportedFeature; 4]> = LazyLock::new(|| {
    [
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

/// gRPC status names Google uses in error envelopes, for streamed errors that carry no HTTP status
/// code.
fn rpc_status_code(status: &str) -> Option<u16> {
    match status {
        "INVALID_ARGUMENT" | "FAILED_PRECONDITION" => Some(400),
        "UNAUTHENTICATED" => Some(401),
        "PERMISSION_DENIED" => Some(403),
        "NOT_FOUND" => Some(404),
        "RESOURCE_EXHAUSTED" => Some(429),
        "UNAVAILABLE" => Some(503),
        _ => None,
    }
}

/// Classify an `error` event of the SSE stream (sent after a 200) exactly like the matching HTTP
/// failure.
pub fn classify_google_interactions_stream_error(
    error: Option<&Value>,
    model_id: &str,
) -> GoogleInteractionsError {
    let status = error
        .and_then(|error| error.get("code"))
        .and_then(Value::as_f64)
        .map(|code| code as u16)
        .or_else(|| {
            error
                .and_then(|error| error.get("status"))
                .and_then(Value::as_str)
                .and_then(rpc_status_code)
        })
        .unwrap_or(500);
    let mut fields = Map::new();
    fields.insert(
        "message".to_owned(),
        Value::String("Google stream error".to_owned()),
    );
    if let Some(Value::Object(error)) = error {
        for (key, value) in error {
            fields.insert(key.clone(), value.clone());
        }
    }
    let body = json!({ "error": Value::Object(fields) }).to_string();
    classify_google_interactions_error(status, &reqwest::header::HeaderMap::new(), &body, model_id)
}

/// Classify a non-2xx response: Google's message plus a hint, and whether it must not be retried.
pub fn classify_google_interactions_error(
    status: u16,
    headers: &reqwest::header::HeaderMap,
    body: &str,
    model_id: &str,
) -> GoogleInteractionsError {
    let error = parse_error_body(body);
    let message = |hint: Option<String>| -> String {
        [
            status.to_string(),
            error.message.clone(),
            hint.unwrap_or_default(),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
    };

    if let Some(name) = unsupported_feature(status, &error) {
        return GoogleInteractionsError {
            message: message(Some(format!(
                "{name} is not supported {GOOGLE_PLAN_UNSUPPORTED_MARKER}."
            ))),
            is_final: true,
        };
    }

    if status == 429 {
        let retry_after = headers
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| {
                let value = value.trim();
                if value.is_empty() {
                    Some(0.0)
                } else {
                    value.parse::<f64>().ok()
                }
            })
            .filter(|value| value.is_finite() && *value >= 0.0);
        let upgrade_only = UPGRADE_TIER.is_match(&error.message)
            && !RETRY_IN.is_match(&error.message)
            && retry_after.is_none();
        let allowance = ALLOWANCE_MESSAGE.is_match(&error.message);
        let zero_limit = error
            .quota
            .as_ref()
            .and_then(|quota| quota.limit)
            .is_some_and(|limit| limit == 0.0);
        // A zero limit is Google's answer for a model outside the plan, not a used-up allowance.
        if !allowance && (zero_limit || upgrade_only) {
            return GoogleInteractionsError {
                message: message(Some(not_on_plan(model_id))),
                is_final: true,
            };
        }
        if allowance
            || error.quota.as_ref().is_some_and(|quota| quota.allowance)
            || retry_after.is_some_and(|wait| wait >= MIN_RESET_SECONDS)
        {
            let resets = retry_after
                .filter(|wait| *wait >= MIN_RESET_SECONDS)
                .map(|wait| format!(" Resets in {}.", format_duration(wait)))
                .unwrap_or_default();
            // All plan models share one allowance, so switching model does not help.
            return GoogleInteractionsError {
                message: message(Some(format!(
                    "{GOOGLE_PLAN_ALLOWANCE_MARKER}.{resets} Use an API key until then."
                ))),
                is_final: true,
            };
        }
        // Google words a burst limit as "Quota exceeded ...PerMinute"; the marker keeps it
        // retryable (utils/retry.rs).
        return GoogleInteractionsError {
            message: message(Some(format!(
                "{GOOGLE_PLAN_RATE_LIMIT_MARKER}; retrying shortly."
            ))),
            is_final: false,
        };
    }
    if status == 400 && PLAN_REFUSAL.is_match(&error.message) {
        return GoogleInteractionsError {
            message: message(Some(not_on_plan(model_id))),
            is_final: true,
        };
    }
    if status == 401 {
        return GoogleInteractionsError {
            message: message(Some(SIGN_IN_AGAIN.to_owned())),
            is_final: true,
        };
    }
    if status == 403
        && (error.reason.as_deref() == Some("ACCESS_TOKEN_SCOPE_INSUFFICIENT")
            || INSUFFICIENT_SCOPES.is_match(&error.message))
    {
        return GoogleInteractionsError {
            message: message(Some(SIGN_IN_AGAIN.to_owned())),
            is_final: true,
        };
    }
    if status == 402 || status == 403 {
        return GoogleInteractionsError {
            message: message(Some(NOT_ELIGIBLE.to_owned())),
            is_final: true,
        };
    }
    GoogleInteractionsError {
        message: message(None),
        is_final: false,
    }
}

fn unsupported_feature(status: u16, error: &ErrorBody) -> Option<&'static str> {
    let zero_limit = error
        .quota
        .as_ref()
        .and_then(|quota| quota.limit)
        .is_some_and(|limit| limit == 0.0);
    let refused = status == 400
        || status == 403
        || (status == 429 && (zero_limit || UPGRADE_TIER.is_match(&error.message)));
    if !refused {
        return None;
    }
    UNSUPPORTED_FEATURES
        .iter()
        .find(|feature| feature.pattern().is_match(&error.message))
        .map(|feature| feature.name)
}

fn not_on_plan(model_id: &str) -> String {
    format!("{model_id} is not available {GOOGLE_PLAN_UNSUPPORTED_MARKER}. Choose another model.")
}

/// "12d 4h", "5h 18m" or "7m" for a number of seconds, rounded up to whole minutes.
fn format_duration(seconds: f64) -> String {
    let total_minutes = (seconds / 60.0).ceil() as i64;
    let days = total_minutes / 1440;
    let hours = (total_minutes % 1440) / 60;
    let minutes = total_minutes % 60;
    if days > 0 {
        return format!("{days}d {hours}h");
    }
    if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

fn is_allowance_violation(violation: &Value) -> bool {
    violation
        .get("quotaId")
        .and_then(Value::as_str)
        .is_some_and(|id| id.contains("Month") || id.contains("Per30Days") || id.contains("Week"))
}

/// Message, `ErrorInfo.reason` and the quota violation from any of the three body shapes; else the
/// raw text.
fn parse_error_body(body: &str) -> ErrorBody {
    let raw = ErrorBody {
        message: body.trim().to_owned(),
        reason: None,
        quota: None,
    };
    let trimmed = body.trim();
    let json = if trimmed.starts_with('[') || trimmed.starts_with('{') {
        Some(trimmed)
    } else {
        trimmed
            .lines()
            .find(|line| line.starts_with("data:"))
            .map(|line| line[5..].trim())
    };
    let Some(json) = json else {
        return raw;
    };
    let Ok(parsed) = serde_json::from_str::<Value>(json) else {
        return raw;
    };
    let first = if parsed.is_array() {
        parsed.get(0)
    } else {
        Some(&parsed)
    };
    let Some(error) = first.and_then(|first| first.get("error")) else {
        return raw;
    };
    let Some(message) = error.get("message").and_then(Value::as_str) else {
        return raw;
    };
    let details: Vec<&Value> = error
        .get("details")
        .and_then(Value::as_array)
        .map(|details| details.iter().collect())
        .unwrap_or_default();
    let reason = details
        .iter()
        .find(|detail| {
            detail
                .get("@type")
                .and_then(Value::as_str)
                .is_some_and(|name| name.ends_with("google.rpc.ErrorInfo"))
        })
        .and_then(|detail| detail.get("reason"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let violations: Vec<&Value> = details
        .iter()
        .find(|detail| {
            detail
                .get("@type")
                .and_then(Value::as_str)
                .is_some_and(|name| name.ends_with("google.rpc.QuotaFailure"))
        })
        .and_then(|detail| detail.get("violations"))
        .and_then(Value::as_array)
        .map(|violations| violations.iter().collect())
        .unwrap_or_default();
    let violation = violations
        .iter()
        .find(|violation| is_allowance_violation(violation))
        .or_else(|| violations.first());
    // `quotaValue` is an int64, which JSON carries as a string.
    let limit = violation
        .and_then(|violation| violation.get("quotaValue"))
        .and_then(|value| match value {
            Value::Number(number) => number.as_f64(),
            Value::String(text) if !text.trim().is_empty() => text.trim().parse::<f64>().ok(),
            _ => None,
        })
        .filter(|limit| limit.is_finite());
    let quota = violation.map(|violation| QuotaViolation {
        allowance: is_allowance_violation(violation),
        limit,
    });
    ErrorBody {
        message: message.to_owned(),
        reason,
        quota,
    }
}
