//! Port of senpi packages/coding-agent/src/core/subscription-limits/usage-endpoints.ts.
//!
//! The usage endpoints subscription providers publish, read into the store's window shape. Claude
//! answers `GET /api/oauth/usage` with `limits[]` (kind `session` / `weekly_all` / `weekly_scoped`,
//! percent 0-100) or, from older servers, the `five_hour` / `seven_day[_<model>]` pair (utilization
//! 0-100); ChatGPT answers `GET /backend-api/wham/usage` with `rate_limit.{primary,secondary}_window`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::Value;

use super::limit_windows::{LimitWindow, window_label};

pub const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
pub const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";

const USAGE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UsageProvider {
    AnthropicSubscription,
    ChatgptSubscription,
}

impl UsageProvider {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AnthropicSubscription => "anthropic-subscription",
            Self::ChatgptSubscription => "chatgpt-subscription",
        }
    }
}

impl serde::Serialize for UsageProvider {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageReading {
    /// A full plan meter need not prevent the next request (senpi#9180).
    pub codex_plan_allowed: bool,
    pub windows: Vec<LimitWindow>,
    pub plan: Option<String>,
}

/// A refused usage request: the status, how long the endpoint asked to be left alone, and the
/// reason it names (`error.code` of its body).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("HTTP {status}")]
pub struct UsageHttpError {
    pub status: u16,
    pub retry_after_ms: Option<i64>,
    pub code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UsageError {
    #[error(transparent)]
    Http(#[from] UsageHttpError),
    #[error("{0}")]
    Other(String),
}

pub type UsageFuture = Pin<Box<dyn Future<Output = Result<Value, UsageError>> + Send>>;
/// `(url, headers)` -> the response's JSON body.
pub type UsageFetch = Arc<dyn Fn(String, Vec<(String, String)>) -> UsageFuture + Send + Sync>;

/// Redirects are never followed: a redirecting usage endpoint is a login wall, and the bearer token
/// must not follow it.
pub fn fetch_usage_json() -> UsageFetch {
    Arc::new(|url, headers| {
        Box::pin(async move {
            let client = maho_ai::utils::http_client::client_builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(USAGE_TIMEOUT)
                .build()
                .map_err(|error| UsageError::Other(error.to_string()))?;
            let mut request = client.get(&url);
            for (name, value) in &headers {
                request = request.header(name, value);
            }
            let response = request.send().await.map_err(|error| {
                if error.is_timeout() {
                    UsageError::Other("request timed out".into())
                } else {
                    UsageError::Other(error.to_string())
                }
            })?;
            let status = response.status();
            if status.is_redirection() {
                return Err(UsageError::Other(format!(
                    "unexpected redirect ({})",
                    status.as_u16()
                )));
            }
            if !status.is_success() {
                let header = response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                let wait = retry_after_ms(header.as_deref(), now_ms());
                let code = refusal_code(response).await;
                return Err(UsageHttpError {
                    status: status.as_u16(),
                    retry_after_ms: wait,
                    code,
                }
                .into());
            }
            response
                .json::<Value>()
                .await
                .map_err(|error| UsageError::Other(error.to_string()))
        })
    })
}

/// `error.code` of a refusal's body; a body that is no JSON, or doesn't arrive, names none.
async fn refusal_code(response: reqwest::Response) -> Option<String> {
    let body = response.json::<Value>().await.ok()?;
    body.get("error")?.get("code")?.as_str().map(str::to_owned)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn retry_after_ms(value: Option<&str>, now: i64) -> Option<i64> {
    let value = value?;
    if let Ok(seconds) = value.trim().parse::<f64>()
        && seconds.is_finite()
        && seconds > 0.0
    {
        return Some((seconds * 1000.0) as i64);
    }
    let delay = chrono::DateTime::parse_from_rfc2822(value)
        .ok()?
        .timestamp_millis()
        - now;
    (delay > 0).then_some(delay)
}

pub async fn read_usage(
    provider: UsageProvider,
    access: &str,
    fetch_json: &UsageFetch,
) -> Result<UsageReading, UsageError> {
    let mut headers = vec![
        ("Authorization".to_owned(), format!("Bearer {access}")),
        ("Accept".to_owned(), "application/json".to_owned()),
    ];
    if provider == UsageProvider::AnthropicSubscription {
        let payload = fetch_json(CLAUDE_USAGE_URL.to_owned(), headers).await?;
        return Ok(UsageReading {
            codex_plan_allowed: false,
            windows: claude_windows_from_usage(&payload),
            plan: None,
        });
    }
    if let Some(account_id) = codex_account_id(access) {
        headers.push(("ChatGPT-Account-Id".to_owned(), account_id));
    }
    let payload = fetch_json(CODEX_USAGE_URL.to_owned(), headers).await?;
    Ok(codex_usage(&payload))
}

fn finite(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite())
}

fn iso_instant(value: Option<&Value>) -> Option<String> {
    let parsed = chrono::DateTime::parse_from_rfc3339(value?.as_str()?).ok()?;
    Some(
        parsed
            .with_timezone(&chrono::Utc)
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string(),
    )
}

fn claude_window(id: &str, label: &str, percent: f64, resets_at: Option<String>) -> LimitWindow {
    LimitWindow {
        id: id.to_owned(),
        label: label.to_owned(),
        window_minutes: Some(if id == "claude:5h" { 300 } else { 10080 }),
        used_percent: percent,
        resets_at,
    }
}

/// `Opus` -> `claude:7d_opus` / `7d opus`, the ids the SDK's `rate_limit_event` uses.
fn scoped_window(model: &str, percent: f64, resets_at: Option<String>) -> LimitWindow {
    let lower = model.to_lowercase();
    let mut slug = String::new();
    let mut in_run = false;
    for character in lower.chars() {
        if character.is_ascii_lowercase() || character.is_ascii_digit() {
            slug.push(character);
            in_run = false;
        } else if !in_run {
            slug.push('_');
            in_run = true;
        }
    }
    claude_window(
        &format!("claude:7d_{slug}"),
        &format!("7d {lower}"),
        percent,
        resets_at,
    )
}

pub fn claude_windows_from_usage(payload: &Value) -> Vec<LimitWindow> {
    let mut windows = Vec::new();
    for limit in payload
        .get("limits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(percent) = finite(limit.get("percent")) else {
            continue;
        };
        let resets_at = iso_instant(limit.get("resets_at"));
        match limit.get("kind").and_then(Value::as_str) {
            Some("session") => windows.push(claude_window("claude:5h", "5h", percent, resets_at)),
            Some("weekly_all") => {
                windows.push(claude_window("claude:7d", "7d", percent, resets_at))
            }
            Some("weekly_scoped") => {
                let model = limit
                    .get("scope")
                    .and_then(|scope| scope.get("model"))
                    .and_then(|model| model.get("display_name"))
                    .and_then(Value::as_str);
                if let Some(model) = model.filter(|model| !model.is_empty()) {
                    windows.push(scoped_window(model, percent, resets_at));
                }
            }
            _ => {}
        }
    }
    if !windows.is_empty() {
        return windows;
    }
    for (key, value) in payload.as_object().into_iter().flatten() {
        let Some(utilization) = finite(value.get("utilization")) else {
            continue;
        };
        let resets_at = iso_instant(value.get("resets_at"));
        if key == "five_hour" {
            windows.push(claude_window("claude:5h", "5h", utilization, resets_at));
        } else if key == "seven_day" {
            windows.push(claude_window("claude:7d", "7d", utilization, resets_at));
        } else if let Some(model) = key.strip_prefix("seven_day_") {
            windows.push(scoped_window(model, utilization, resets_at));
        }
    }
    windows
}

fn amount(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    let number = match value {
        Value::String(text) if !text.trim().is_empty() => text.trim().parse::<f64>().ok(),
        other => other.as_f64(),
    };
    number.filter(|number| number.is_finite())
}

// The plan verdict does not cover separately metered features. Never infer funding from a balance alone.
fn codex_plan_allowed(data: &Value, rate: Option<&Value>) -> bool {
    fn object(value: Option<&Value>) -> Option<&serde_json::Map<String, Value>> {
        value.and_then(Value::as_object)
    }
    let rate = object(rate);
    if rate.and_then(|r| r.get("limit_reached")) == Some(&Value::Bool(false)) {
        return rate.and_then(|r| r.get("allowed")) == Some(&Value::Bool(true));
    }
    if rate.and_then(|r| r.get("limit_reached")) != Some(&Value::Bool(true)) {
        return false;
    }
    let credits = object(data.get("credits"));
    if credits.and_then(|c| c.get("has_credits")) != Some(&Value::Bool(true))
        && credits.and_then(|c| c.get("unlimited")) != Some(&Value::Bool(true))
    {
        return false;
    }
    if credits.and_then(|c| c.get("overage_limit_reached")) == Some(&Value::Bool(true)) {
        return false;
    }
    let spend = object(data.get("spend_control"));
    // deviation: upstream reads a null verdict as reached; here null is no verdict, so the cap below decides.
    if let Some(reached) = spend
        .and_then(|s| s.get("reached"))
        .filter(|reached| !reached.is_null())
    {
        return reached == &Value::Bool(false);
    }
    let cap = object(spend.and_then(|s| s.get("individual_limit")));
    let used = amount(cap.and_then(|c| c.get("used")));
    let limit = amount(cap.and_then(|c| c.get("limit")));
    if let (Some(used), Some(limit)) = (used, limit) {
        return used < limit;
    }
    if let Some(remaining) = amount(cap.and_then(|c| c.get("remaining"))) {
        return remaining > 0.0;
    }
    amount(cap.and_then(|c| c.get("used_percent"))).unwrap_or(0.0) < 100.0
}

pub fn codex_usage(payload: &Value) -> UsageReading {
    let rate_limit = payload.get("rate_limit");
    let mut windows = Vec::new();
    for slot in ["primary", "secondary"] {
        let Some(window) = rate_limit.and_then(|limit| limit.get(format!("{slot}_window"))) else {
            continue;
        };
        let Some(used) = finite(window.get("used_percent")) else {
            continue;
        };
        let minutes = finite(window.get("limit_window_seconds"))
            .map(|seconds| (seconds / 60.0).round() as u64);
        let resets_at = finite(window.get("reset_at"))
            .and_then(|seconds| chrono::DateTime::from_timestamp_millis((seconds * 1000.0) as i64))
            .map(|instant| instant.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string());
        windows.push(LimitWindow {
            id: format!("codex:{slot}"),
            label: window_label(minutes, slot),
            window_minutes: minutes,
            used_percent: used,
            resets_at,
        });
    }
    let plan = payload
        .get("plan_type")
        .and_then(Value::as_str)
        .filter(|plan| !plan.is_empty())
        .map(str::to_owned);
    UsageReading {
        codex_plan_allowed: codex_plan_allowed(payload, rate_limit),
        windows,
        plan,
    }
}

/// The ChatGPT account id lives in the access token's claims; a token that will not decode sends none.
fn codex_account_id(token: &str) -> Option<String> {
    let payload = token
        .split('.')
        .nth(1)
        .filter(|payload| !payload.is_empty())?;
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    let claims: Value = serde_json::from_slice(&bytes).ok()?;
    let auth = claims.get("https://api.openai.com/auth")?;
    ["chatgpt_account_id", "account_id"].iter().find_map(|key| {
        auth.get(*key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retry_after_parses_seconds_and_dates() {
        assert_eq!(retry_after_ms(None, 0), None);
        assert_eq!(retry_after_ms(Some("30"), 0), Some(30_000));
        assert_eq!(retry_after_ms(Some("0"), 0), None);
        assert_eq!(
            retry_after_ms(Some("Thu, 01 Jan 1970 00:00:10 GMT"), 4_000),
            Some(6_000)
        );
        assert_eq!(
            retry_after_ms(Some("Thu, 01 Jan 1970 00:00:10 GMT"), 20_000),
            None
        );
        assert_eq!(retry_after_ms(Some("soon"), 0), None);
    }

    #[test]
    fn claude_limits_array_maps_to_store_ids() {
        let windows = claude_windows_from_usage(&json!({"limits": [
            {"kind": "session", "percent": 12.5, "resets_at": "2026-01-01T00:00:00Z"},
            {"kind": "weekly_all", "percent": 40},
            {"kind": "weekly_scoped", "percent": 7, "scope": {"model": {"display_name": "Opus 4"}}},
            {"kind": "session"}
        ]}));
        let ids: Vec<_> = windows.iter().map(|window| window.id.as_str()).collect();
        assert_eq!(ids, ["claude:5h", "claude:7d", "claude:7d_opus_4"]);
        assert_eq!(
            windows[0].resets_at.as_deref(),
            Some("2026-01-01T00:00:00.000Z")
        );
        assert_eq!(windows[2].label, "7d opus 4");
        assert_eq!(windows[2].window_minutes, Some(10080));
    }

    #[test]
    fn claude_legacy_shape_is_the_fallback() {
        let windows = claude_windows_from_usage(
            &json!({"five_hour": {"utilization": 3}, "seven_day": {"utilization": 4}, "seven_day_sonnet": {"utilization": 5}, "other": {}}),
        );
        let ids: Vec<_> = windows.iter().map(|window| window.id.as_str()).collect();
        assert_eq!(ids, ["claude:5h", "claude:7d", "claude:7d_sonnet"]);
    }

    #[test]
    fn codex_windows_and_plan_are_read() {
        let reading = codex_usage(
            &json!({"plan_type": "pro", "rate_limit": {"primary_window": {"used_percent": 20, "limit_window_seconds": 18000, "reset_at": 1}, "secondary_window": {"used_percent": 1}}}),
        );
        assert_eq!(reading.plan.as_deref(), Some("pro"));
        assert_eq!(reading.windows[0].id, "codex:primary");
        assert_eq!(reading.windows[0].window_minutes, Some(300));
        assert_eq!(
            reading.windows[0].resets_at.as_deref(),
            Some("1970-01-01T00:00:01.000Z")
        );
        assert_eq!(reading.windows[1].id, "codex:secondary");
        assert_eq!(reading.windows[1].window_minutes, None);
    }

    /// senpi#9180: under its limit a plan serves only when the endpoint allows it, and past it only on usable credits.
    #[test]
    fn codex_plan_allowed_follows_the_limit_verdict_and_usable_credits() {
        let full = |credits: Value| {
            json!({
                "rate_limit": {"allowed": false, "limit_reached": true},
                "credits": credits
            })
        };
        for (payload, allowed) in [
            (json!({}), false),
            (json!({"rate_limit": {"allowed": true}}), false),
            (json!({"rate_limit": {"limit_reached": false}}), false),
            (
                json!({"rate_limit": {"limit_reached": false, "allowed": false}}),
                false,
            ),
            (
                json!({"rate_limit": {"limit_reached": false, "allowed": true}}),
                true,
            ),
            (full(Value::Null), false),
            (
                full(json!({"has_credits": false, "unlimited": false})),
                false,
            ),
            (full(json!({"balance": "12.5"})), false),
            (full(json!({"has_credits": true})), true),
            (full(json!({"unlimited": true})), true),
            (
                full(json!({"has_credits": true, "overage_limit_reached": false})),
                true,
            ),
            (
                full(json!({"has_credits": true, "overage_limit_reached": true})),
                false,
            ),
        ] {
            assert_eq!(
                codex_usage(&payload).codex_plan_allowed,
                allowed,
                "{payload}"
            );
        }
    }

    /// senpi#9180: credits fund a full plan only within the spend control; without a verdict its individual cap decides.
    #[test]
    fn codex_plan_allowed_stays_within_the_spend_control() {
        for (spend_control, allowed) in [
            (json!({"reached": false}), true),
            (json!({"reached": true}), false),
            // A verdict outranks the cap beside it.
            (
                json!({"reached": false, "individual_limit": {"used": 10, "limit": 10}}),
                true,
            ),
            (
                json!({"reached": true, "individual_limit": {"used": 1, "limit": 10}}),
                false,
            ),
            (json!({"reached": null}), true),
            (
                json!({"reached": null, "individual_limit": {"used": 9, "limit": 10}}),
                true,
            ),
            (
                json!({"reached": null, "individual_limit": {"used": 10, "limit": 10}}),
                false,
            ),
            // The absolute amounts come first, then what remains, then the rounded percentage.
            (
                json!({"individual_limit": {"used": 9, "limit": 10, "remaining": 0}}),
                true,
            ),
            (
                json!({"individual_limit": {"used": " 10 ", "limit": " 10 "}}),
                false,
            ),
            (
                json!({"individual_limit": {"remaining": 1, "used_percent": 100}}),
                true,
            ),
            (json!({"individual_limit": {"remaining": 0}}), false),
            (json!({"individual_limit": {"remaining": " 0 "}}), false),
            (json!({"individual_limit": {"used_percent": 99}}), true),
            (json!({"individual_limit": {"used_percent": 100}}), false),
            (
                json!({"individual_limit": {"used_percent": " 100 "}}),
                false,
            ),
            (json!({"individual_limit": {}}), true),
        ] {
            let payload = json!({
                "rate_limit": {"allowed": false, "limit_reached": true},
                "credits": {"has_credits": true},
                "spend_control": spend_control
            });
            assert_eq!(
                codex_usage(&payload).codex_plan_allowed,
                allowed,
                "{payload}"
            );
        }
    }

    #[test]
    fn account_id_comes_from_the_token_claims() {
        let claims = URL_SAFE_NO_PAD.encode(
            json!({"https://api.openai.com/auth": {"chatgpt_account_id": "acct"}}).to_string(),
        );
        assert_eq!(
            codex_account_id(&format!("h.{claims}.s")).as_deref(),
            Some("acct")
        );
        assert_eq!(codex_account_id("not-a-jwt"), None);
        assert_eq!(codex_account_id("h.!!!.s"), None);
    }
}
