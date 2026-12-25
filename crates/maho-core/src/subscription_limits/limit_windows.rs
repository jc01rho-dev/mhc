//! Port of senpi packages/coding-agent/src/core/subscription-limits/limit-windows.ts.
//!
//! The limit windows a subscription reports with its responses, read into one shape: which window
//! (5-hour, weekly, ...), how much of it is used, and when it resets. A window nothing reported is
//! absent, never 0%.

use std::collections::{BTreeSet, HashMap};

use serde_json::Value;

/// One reported limit window.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitWindow {
    /// Stable key within an account: `<limit>:<window>` (`codex:primary`, `claude:5h`).
    pub id: String,
    /// What the window is, as a person reads it: `5h`, `7d`, `7d opus`.
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_minutes: Option<u64>,
    /// 0-100.
    pub used_percent: f64,
    /// ISO timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
}

const SCOPED_WEEK: &str = "claude:7d_";

/// The model family a weekly scoped window belongs to, or `None` for an account window. Even an
/// unfamiliar weekly scope from the usage endpoint is not an account quota (senpi#9060).
pub fn window_model(window: &LimitWindow) -> Option<&str> {
    window.id.strip_prefix(SCOPED_WEEK)
}

pub fn is_account_window(window: &LimitWindow) -> bool {
    window_model(window).is_none()
}

fn number(value: Option<&String>) -> Option<f64> {
    let text = value?.trim();
    if text.is_empty() {
        return None;
    }
    text.parse::<f64>().ok().filter(|parsed| parsed.is_finite())
}

fn iso(epoch_seconds: Option<f64>) -> Option<String> {
    let millis = (epoch_seconds? * 1000.0).round();
    if !millis.is_finite() || millis.abs() > 8.64e15 {
        return None;
    }
    // Bounded above, so the cast is exact.
    let instant = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(millis as i64)?;
    Some(instant.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

/// `300` -> `5h`, `10080` -> `7d`, otherwise minutes.
pub fn window_label(minutes: Option<u64>, fallback: &str) -> String {
    match minutes {
        None | Some(0) => fallback.to_owned(),
        Some(minutes) if minutes % 1440 == 0 => format!("{}d", minutes / 1440),
        Some(minutes) if minutes % 60 == 0 => format!("{}h", minutes / 60),
        Some(minutes) => format!("{minutes}m"),
    }
}

fn lower(headers: &HashMap<String, String>) -> HashMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| (name.to_lowercase(), value.clone()))
        .collect()
}

fn minutes_u64(minutes: Option<f64>) -> Option<u64> {
    // Fractional or negative window lengths carry no usable label; JS would print them verbatim.
    minutes
        .filter(|value| *value >= 0.0 && value.fract() == 0.0 && *value < 9.0e15)
        .map(|value| value as u64)
}

fn codex_window(
    headers: &HashMap<String, String>,
    family: &str,
    slot: &str,
) -> Option<LimitWindow> {
    let used = number(headers.get(&format!("x-{family}-{slot}-used-percent")))?;
    let minutes = number(headers.get(&format!("x-{family}-{slot}-window-minutes")));
    let reset_at = number(headers.get(&format!("x-{family}-{slot}-reset-at")));
    // The same rule the Codex client applies: an all-zero window carries no information.
    if used == 0.0 && minutes.unwrap_or(0.0) == 0.0 && reset_at.is_none() {
        return None;
    }
    let limit = family.replace('-', "_");
    let window_minutes = minutes_u64(minutes);
    let label = if limit == "codex" {
        window_label(window_minutes, slot)
    } else {
        format!("{} {limit}", window_label(window_minutes, slot))
    };
    Some(LimitWindow {
        id: format!("{limit}:{slot}"),
        label,
        window_minutes,
        used_percent: used,
        resets_at: iso(reset_at),
    })
}

/// Every Codex limit family the response headers carry.
pub fn codex_windows_from_headers(raw: &HashMap<String, String>) -> Vec<LimitWindow> {
    let headers = lower(raw);
    let mut families = BTreeSet::new();
    for name in headers.keys() {
        let family = name
            .strip_prefix("x-")
            .and_then(|rest| {
                rest.strip_suffix("-primary-used-percent")
                    .or_else(|| rest.strip_suffix("-secondary-used-percent"))
            })
            .filter(|family| {
                !family.is_empty()
                    && family
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            });
        if let Some(family) = family {
            families.insert(family.to_owned());
        }
    }
    families
        .iter()
        .flat_map(|family| {
            ["primary", "secondary"]
                .into_iter()
                .filter_map(|slot| codex_window(&headers, family, slot))
        })
        .collect()
}

const CLAUDE_WINDOWS: [(&str, u64); 2] = [("5h", 300), ("7d", 10080)];

/// Claude's unified rate-limit headers (utilization is a 0-1 fraction).
pub fn claude_windows_from_headers(raw: &HashMap<String, String>) -> Vec<LimitWindow> {
    let headers = lower(raw);
    CLAUDE_WINDOWS
        .iter()
        .filter_map(|(key, minutes)| {
            let utilization =
                number(headers.get(&format!("anthropic-ratelimit-unified-{key}-utilization")))?;
            let resets_at = iso(number(
                headers.get(&format!("anthropic-ratelimit-unified-{key}-reset")),
            ));
            Some(LimitWindow {
                id: format!("claude:{key}"),
                label: (*key).to_owned(),
                window_minutes: Some(*minutes),
                used_percent: (utilization * 10_000.0).round() / 100.0,
                resets_at,
            })
        })
        .collect()
}

fn sdk_window(kind: &str) -> Option<(&'static str, &'static str, u64)> {
    match kind {
        "five_hour" => Some(("claude:5h", "5h", 300)),
        "seven_day" => Some(("claude:7d", "7d", 10080)),
        "seven_day_opus" => Some(("claude:7d_opus", "7d opus", 10080)),
        "seven_day_sonnet" => Some(("claude:7d_sonnet", "7d sonnet", 10080)),
        "seven_day_fable" => Some(("claude:7d_fable", "7d fable", 10080)),
        "seven_day_haiku" => Some(("claude:7d_haiku", "7d haiku", 10080)),
        "seven_day_mythos" => Some(("claude:7d_mythos", "7d mythos", 10080)),
        _ => None,
    }
}

fn sdk_reading_window(kind: &str, reading: Option<&Value>) -> Option<LimitWindow> {
    let (id, label, minutes) = sdk_window(kind)?;
    let reading = reading?;
    let utilization = reading.get("utilization").and_then(Value::as_f64)?;
    let resets_at = iso(reading.get("resetsAt").and_then(Value::as_f64));
    Some(LimitWindow {
        id: id.to_owned(),
        label: label.to_owned(),
        window_minutes: Some(minutes),
        // Above 100 when usage runs past the window's cap: kept, so the window reads as exhausted.
        used_percent: (utilization * 10_000.0).round() / 100.0,
        resets_at,
    })
}

/// The Claude SDK's `rate_limit_event` (`rate_limit_info`: type, 0-1 utilization, reset epoch seconds).
/// The bundled CLI sets the top-level `utilization` only when a window nears its limit; every event carries
/// each window's reading under `unifiedWindows`, which the SDK typings omit (senpi#6361). The top-level
/// reading wins for its own window.
pub fn claude_windows_from_sdk_event(data: &Value) -> Vec<LimitWindow> {
    if data.get("type").and_then(Value::as_str) != Some("rate_limit_event") {
        return Vec::new();
    }
    let info = data.get("rate_limit_info");
    let mut windows: Vec<LimitWindow> = Vec::new();
    if let Some(unified) = info
        .and_then(|info| info.get("unifiedWindows"))
        .and_then(Value::as_object)
    {
        for (kind, reading) in unified {
            if let Some(window) = sdk_reading_window(kind, Some(reading)) {
                match windows.iter_mut().find(|existing| existing.id == window.id) {
                    Some(existing) => *existing = window,
                    None => windows.push(window),
                }
            }
        }
    }
    let top = info
        .and_then(|info| info.get("rateLimitType"))
        .and_then(Value::as_str)
        .and_then(|kind| sdk_reading_window(kind, info));
    if let Some(top) = top {
        match windows.iter_mut().find(|existing| existing.id == top.id) {
            Some(existing) => *existing = top,
            None => windows.push(top),
        }
    }
    windows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn labels_follow_the_largest_whole_unit() {
        assert_eq!(window_label(Some(300), "x"), "5h");
        assert_eq!(window_label(Some(10080), "x"), "7d");
        assert_eq!(window_label(Some(45), "x"), "45m");
        assert_eq!(window_label(None, "primary"), "primary");
        assert_eq!(window_label(Some(0), "primary"), "primary");
    }

    #[test]
    fn codex_headers_become_windows_and_all_zero_windows_vanish() {
        let raw = headers(&[
            ("X-Codex-Primary-Used-Percent", "42"),
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-primary-reset-at", "1700000000"),
            ("x-codex-secondary-used-percent", "0"),
        ]);
        let windows = codex_windows_from_headers(&raw);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id, "codex:primary");
        assert_eq!(windows[0].label, "5h");
        assert_eq!(
            windows[0].resets_at.as_deref(),
            Some("2023-11-14T22:13:20.000Z")
        );
    }

    #[test]
    fn claude_headers_scale_the_fraction() {
        let raw = headers(&[("anthropic-ratelimit-unified-5h-utilization", "0.256")]);
        let windows = claude_windows_from_headers(&raw);
        assert_eq!(windows.len(), 1);
        assert!((windows[0].used_percent - 25.6).abs() < 1e-9);
        assert_eq!(windows[0].resets_at, None);
    }

    #[test]
    fn sdk_event_maps_known_window_types_only() {
        let event = serde_json::json!({"type": "rate_limit_event", "rate_limit_info": {"rateLimitType": "seven_day_opus", "utilization": 0.5}});
        assert_eq!(claude_windows_from_sdk_event(&event)[0].label, "7d opus");
        let unknown = serde_json::json!({"type": "rate_limit_event", "rate_limit_info": {"rateLimitType": "other", "utilization": 0.5}});
        assert!(claude_windows_from_sdk_event(&unknown).is_empty());
    }

    // Shaped like the bundled CLI's plain "allowed" event on an ordinary turn (senpi#6361).
    fn ordinary_turn_event() -> Value {
        serde_json::json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "allowed",
                "resetsAt": 1_784_000_000_u64,
                "rateLimitType": "five_hour",
                "isUsingOverage": false,
                "unifiedWindows": {
                    "five_hour": {"utilization": 0.25, "resetsAt": 1_784_000_000_u64},
                    "seven_day": {"utilization": 1.04, "resetsAt": 1_784_400_000_u64},
                    "seven_day_overage_included": {"utilization": 0.4, "resetsAt": 1_784_400_000_u64}
                }
            }
        })
    }

    #[test]
    fn unified_windows_fill_session_and_weekly_and_keep_a_reading_past_the_cap() {
        assert_eq!(
            claude_windows_from_sdk_event(&ordinary_turn_event()),
            vec![
                LimitWindow {
                    id: "claude:5h".into(),
                    label: "5h".into(),
                    window_minutes: Some(300),
                    used_percent: 25.0,
                    resets_at: Some("2026-07-14T03:33:20.000Z".into()),
                },
                LimitWindow {
                    id: "claude:7d".into(),
                    label: "7d".into(),
                    window_minutes: Some(10080),
                    used_percent: 104.0,
                    resets_at: Some("2026-07-18T18:40:00.000Z".into()),
                },
            ]
        );
    }

    #[test]
    fn top_level_reading_wins_for_its_own_window() {
        let event = serde_json::json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "rateLimitType": "five_hour",
                "utilization": 0.91,
                "resetsAt": 1_784_000_000_u64,
                "unifiedWindows": {"five_hour": {"utilization": 0.5, "resetsAt": 1_783_000_000_u64}}
            }
        });
        assert_eq!(
            claude_windows_from_sdk_event(&event),
            vec![LimitWindow {
                id: "claude:5h".into(),
                label: "5h".into(),
                window_minutes: Some(300),
                used_percent: 91.0,
                resets_at: Some("2026-07-14T03:33:20.000Z".into()),
            }]
        );
    }

    #[test]
    fn an_ordinary_turn_fills_the_accounts_session_and_weekly_rows_in_the_limit_store() {
        let store = crate::subscription_limits::limit_store::SubscriptionLimitStore::new();
        let now = chrono::DateTime::from_timestamp(1_784_000_000, 0).expect("valid instant");
        store.record(
            "anthropic-subscription",
            "team",
            &claude_windows_from_sdk_event(&ordinary_turn_event()),
            now,
        );
        let rows: Vec<(String, Vec<String>)> = store
            .snapshot()
            .into_iter()
            .map(|limits| {
                (
                    limits.account,
                    limits.windows.into_iter().map(|window| window.id).collect(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![(
                "team".to_owned(),
                vec!["claude:5h".to_owned(), "claude:7d".to_owned()]
            )]
        );
    }

    #[test]
    fn weekly_model_windows_keep_the_top_level_reading_and_ignore_overage() {
        let reset = 1_784_000_000_u64;
        let event = serde_json::json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "rateLimitType": "seven_day_fable",
                "utilization": 1,
                "resetsAt": reset,
                "unifiedWindows": {
                    "seven_day_fable": {"utilization": 0.7},
                    "seven_day_overage_included": {"utilization": 1},
                    "seven_day_haiku": {"utilization": 0.2}
                }
            }
        });
        assert_eq!(
            claude_windows_from_sdk_event(&event),
            vec![
                LimitWindow {
                    id: "claude:7d_fable".into(),
                    label: "7d fable".into(),
                    window_minutes: Some(10080),
                    used_percent: 100.0,
                    resets_at: Some("2026-07-14T03:33:20.000Z".into()),
                },
                LimitWindow {
                    id: "claude:7d_haiku".into(),
                    label: "7d haiku".into(),
                    window_minutes: Some(10080),
                    used_percent: 20.0,
                    resets_at: None,
                },
            ]
        );
        assert_eq!(
            window_model(&claude_windows_from_sdk_event(&event)[0]),
            Some("fable")
        );
        assert!(!is_account_window(
            &claude_windows_from_sdk_event(&event)[0]
        ));
        assert!(is_account_window(&LimitWindow {
            id: "claude:5h".into(),
            label: "5h".into(),
            window_minutes: Some(300),
            used_percent: 10.0,
            resets_at: None,
        }));
    }

    #[test]
    fn malformed_unified_entries_are_ignored() {
        let event = serde_json::json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "allowed",
                "unifiedWindows": {
                    "five_hour": {"utilization": "0.2"},
                    "seven_day": null,
                    "unknown_window": {"utilization": 0.3}
                }
            }
        });
        assert!(claude_windows_from_sdk_event(&event).is_empty());
    }
}
