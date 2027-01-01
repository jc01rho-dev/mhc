//! Port of senpi packages/coding-agent/src/core/subscription-limits/usage-capacity.ts.
//!
//! Whether usage the provider reported AFTER a limit hold began shows the account can serve again
//! (senpi#6536). A provider can lift a limit before the reset it stated (a usage reset the user
//! redeemed); the stated reset is then only a ceiling. Only a reading newer than the hold counts,
//! every account window must be under its limit (or already past its reset), and a reading with no
//! account windows or an error says nothing (senpi#9060).

use super::limit_store::{AccountLimits, TOKEN_EXPIRED};
use super::limit_windows::{LimitWindow, is_account_window};

fn epoch_ms(iso: &str) -> Option<f64> {
    chrono::DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|at| at.timestamp_millis() as f64)
}

/// The account windows a successful reading newer than `since` (epoch ms) reported.
pub fn account_windows_since(limits: &AccountLimits, since_ms: f64) -> Vec<&LimitWindow> {
    if limits
        .error
        .as_deref()
        .is_some_and(|error| error != TOKEN_EXPIRED)
    {
        return Vec::new();
    }
    let newer = epoch_ms(&limits.reported_at).is_some_and(|reported_at| reported_at > since_ms);
    if !newer {
        return Vec::new();
    }
    limits
        .windows
        .iter()
        .filter(|window| is_account_window(window))
        .collect()
}

pub fn usage_shows_capacity(limits: &AccountLimits, since_ms: f64, now_ms: f64) -> bool {
    let windows = account_windows_since(limits, since_ms);
    !windows.is_empty()
        && windows.iter().all(|window| {
            if window.used_percent < 100.0 {
                return true;
            }
            if limits.provider == "chatgpt-subscription"
                && limits.codex_plan_allowed
                && matches!(window.id.as_str(), "codex:primary" | "codex:secondary")
            {
                return true;
            }
            window
                .resets_at
                .as_deref()
                .and_then(epoch_ms)
                .is_some_and(|resets_at| resets_at <= now_ms)
        })
}

/// The accounts of `provider` whose reported usage, newer than `since`, shows they can serve again.
pub fn accounts_with_capacity(
    snapshot: &[AccountLimits],
    provider: &str,
    since_ms: f64,
    now_ms: f64,
) -> Vec<String> {
    snapshot
        .iter()
        .filter(|limits| {
            limits.provider == provider && usage_shows_capacity(limits, since_ms, now_ms)
        })
        .map(|limits| limits.account.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: &str, used: f64, resets_at: Option<&str>) -> LimitWindow {
        LimitWindow {
            id: id.to_owned(),
            label: id.to_owned(),
            window_minutes: Some(10080),
            used_percent: used,
            resets_at: resets_at.map(str::to_owned),
        }
    }

    fn limits(account: &str, windows: Vec<LimitWindow>) -> AccountLimits {
        AccountLimits {
            provider: "p".into(),
            account: account.into(),
            windows,
            reported_at: "2026-12-20T04:00:00.000Z".into(),
            window_reported_at: None,
            plan: None,
            codex_plan_allowed: false,
            error: None,
        }
    }

    #[test]
    fn a_model_window_never_shows_account_capacity_and_account_readings_still_do() {
        let now = epoch_ms("2026-12-20T04:00:00.000Z").expect("now");
        let since = now - 10.0;
        let mixed = limits(
            "mixed",
            vec![
                window("claude:5h", 20.0, None),
                window("claude:7d_fable", 100.0, Some("2026-12-25T00:00:00.000Z")),
            ],
        );
        let model_only = limits("model-only", vec![window("claude:7d_fable", 20.0, None)]);
        assert!(usage_shows_capacity(&mixed, since, now));
        assert!(!usage_shows_capacity(&model_only, since, now));
        assert_eq!(account_windows_since(&mixed, since).len(), 1);
        assert!(account_windows_since(&model_only, since).is_empty());

        let snapshot = vec![mixed, model_only];
        assert_eq!(
            accounts_with_capacity(&snapshot, "p", since, now),
            ["mixed"]
        );
    }

    /// senpi#9180: the plan verdict covers a ChatGPT account's own full plan windows, not another provider's record
    /// nor a separately metered feature.
    #[test]
    fn an_allowed_chatgpt_plan_shows_capacity_past_its_full_plan_windows_only() {
        let now = epoch_ms("2026-12-20T04:00:00.000Z").expect("now");
        let since = now - 10.0;
        for (provider, codex_plan_allowed, ids, capacity) in [
            (
                "chatgpt-subscription",
                true,
                ["codex:primary", "codex:secondary"],
                true,
            ),
            (
                "chatgpt-subscription",
                false,
                ["codex:primary", "codex:secondary"],
                false,
            ),
            (
                "anthropic-subscription",
                true,
                ["codex:primary", "codex:secondary"],
                false,
            ),
            (
                "chatgpt-subscription",
                true,
                ["codex:primary", "codex_other:primary"],
                false,
            ),
        ] {
            let full = ids.map(|id| window(id, 100.0, Some("2026-12-25T00:00:00.000Z")));
            let reading = AccountLimits {
                provider: provider.into(),
                codex_plan_allowed,
                ..limits("plan", full.to_vec())
            };
            assert_eq!(
                usage_shows_capacity(&reading, since, now),
                capacity,
                "{reading:?}"
            );
        }
    }

    #[test]
    fn an_error_or_a_stale_reading_shows_nothing() {
        let now = epoch_ms("2026-12-20T04:00:00.000Z").expect("now");
        let since = now - 10.0;
        let mut errored = limits("errored", vec![window("claude:5h", 20.0, None)]);
        errored.error = Some("unavailable".into());
        let mut stale = limits("stale", vec![window("claude:5h", 20.0, None)]);
        stale.reported_at = "2026-12-20T03:00:00.000Z".into();
        assert!(!usage_shows_capacity(&errored, since, now));
        assert!(!usage_shows_capacity(&stale, since, now));
        assert!(accounts_with_capacity(&[errored, stale], "p", since, now).is_empty());
    }
}
