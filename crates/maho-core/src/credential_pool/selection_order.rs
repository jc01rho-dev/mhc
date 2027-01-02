//! Port of senpi packages/coding-agent/src/core/credential-pool/selection-order.ts.

use maho_ai::auth::pool::select::{NamedSlot, apply_account_order};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::credential_pool::round_robin_state::{RoundRobinState, round_robin_state};
use crate::subscription_limits::limit_store::{
    AccountLimits, SubscriptionLimitStore, subscription_limits,
};

/// How a provider's pool picks the account a new session starts on (omo#10146).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AccountStrategy {
    /// The session-affine rendezvous order, with the user's stored order taking precedence.
    #[default]
    CacheAffine,
    /// The user's stored order, then the remaining accounts in their stored order.
    FillFirst,
    /// Consecutive new sessions take consecutive accounts.
    RoundRobin,
}

/// senpi `parseAccountStrategy`: an absent value names no strategy; any value but the three names is an error naming
/// `field`.
pub fn parse_account_strategy(
    value: Option<&Value>,
    field: &str,
) -> Result<Option<AccountStrategy>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value.as_str() {
        Some("cache-affine") => Ok(Some(AccountStrategy::CacheAffine)),
        Some("fill-first") => Ok(Some(AccountStrategy::FillFirst)),
        Some("round-robin") => Ok(Some(AccountStrategy::RoundRobin)),
        _ => Err(format!(
            r#"{field} must be "cache-affine", "fill-first", or "round-robin""#
        )),
    }
}

/// The `models.json` credential policy's `accountStrategy`, whose error names the field like the schema does.
pub fn deserialize_account_strategy<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<AccountStrategy>, D::Error> {
    let value = Value::deserialize(deserializer)?;
    parse_account_strategy(Some(&value), "accountStrategy").map_err(serde::de::Error::custom)
}

/// All strategies share the user's stored order; only cache-affine uses HRW as its base.
pub fn order_accounts<T: NamedSlot + Clone>(
    accounts: &[T],
    ranked: &[T],
    account_order: Option<&[String]>,
    strategy: AccountStrategy,
    offset: usize,
) -> Vec<T> {
    match strategy {
        AccountStrategy::CacheAffine => apply_account_order(account_order, ranked),
        AccountStrategy::FillFirst => apply_account_order(account_order, accounts),
        AccountStrategy::RoundRobin => {
            let mut ordered = apply_account_order(account_order, accounts);
            if !ordered.is_empty() {
                let start = offset % ordered.len();
                ordered.rotate_left(start);
            }
            ordered
        }
    }
}

/// A reading of a window that names no reset stops counting this long after it was reported (senpi#5100).
const READING_WITHOUT_RESET_TTL_MS: i64 = 24 * 60 * 60_000;

/// The share of a window at which an account counts as near its limit (omo#9234).
const NEAR_LIMIT_PERCENT: f64 = 95.0;

const WEEKLY_WINDOW_MINUTES: u64 = 7 * 24 * 60;
const WEEKLY_TIE_MAX_PERCENTAGE_POINTS: f64 = 5.0;
const WEEKLY_TIE_MAX_READING_AGE_MS: i64 = 15 * 60_000;
const WEEKLY_TIE_EARLY_RESET_MS: i64 = 24 * 60 * 60_000;

#[derive(Clone, Copy)]
struct WeeklyCapacity {
    used_percent: f64,
    resets_at: i64,
}

fn epoch_ms(iso: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|at| at.timestamp_millis())
}

/// An unreadable reset never counts as passed (`Date.parse` is NaN); an unreadable report time never counts as fresh.
fn window_still_live(resets_at: Option<&str>, reported_at: &str, now: i64) -> bool {
    match resets_at {
        Some(resets_at) => epoch_ms(resets_at).is_none_or(|resets_at| resets_at > now),
        None => epoch_ms(reported_at)
            .is_some_and(|reported_at| now - reported_at < READING_WITHOUT_RESET_TTL_MS),
    }
}

/// What a headroom preference reads (senpi `SlotHeadroom`).
#[derive(Debug, Clone, Default)]
pub struct HeadroomPreference {
    /// The requested model: a model-scoped window only counts for its own family (senpi#9060).
    pub model: Option<String>,
    pub provider: String,
    pub limits: Vec<AccountLimits>,
    /// Epoch milliseconds.
    pub now: i64,
    /// A session's held or resident account, which leads the order.
    pub preferred_account: Option<String>,
    /// The account an earlier headroom skip moved the session to; it only breaks a headroom tie (senpi#5100).
    pub headroom_memory: Option<String>,
    /// For new sessions only, prefer a similarly used weekly window that resets within 24 hours (senpi#6824).
    pub weekly_reset_tie_break: bool,
}

fn fresh_limits(limits: Option<&AccountLimits>, now: i64) -> Option<&AccountLimits> {
    let limits = limits?;
    for window in &limits.windows {
        if window
            .resets_at
            .as_deref()
            .and_then(epoch_ms)
            .is_some_and(|resets_at| resets_at <= now)
        {
            continue;
        }
        let reported_at = limits
            .window_reported_at
            .as_ref()
            .and_then(|times| times.get(&window.id))
            .map(String::as_str)
            .unwrap_or(&limits.reported_at);
        let reported_at = epoch_ms(reported_at)?;
        if now - reported_at > WEEKLY_TIE_MAX_READING_AGE_MS {
            return None;
        }
    }
    Some(limits)
}

fn weekly_capacity(limits: &AccountLimits, now: i64) -> Option<WeeklyCapacity> {
    let mut selected: Option<WeeklyCapacity> = None;
    for window in &limits.windows {
        if window.window_minutes != Some(WEEKLY_WINDOW_MINUTES) || !window.used_percent.is_finite()
        {
            continue;
        }
        let Some(resets_at) = window.resets_at.as_deref().and_then(epoch_ms) else {
            continue;
        };
        if resets_at <= now {
            continue;
        }
        let better = match selected {
            None => true,
            Some(current) => {
                window.used_percent > current.used_percent
                    || (window.used_percent == current.used_percent
                        && resets_at < current.resets_at)
            }
        };
        if better {
            selected = Some(WeeklyCapacity {
                used_percent: window.used_percent,
                resets_at,
            });
        }
    }
    selected
}

fn has_comparable_usage(limits: &AccountLimits, now: i64) -> bool {
    limits.windows.iter().all(|window| {
        window
            .resets_at
            .as_deref()
            .and_then(epoch_ms)
            .is_some_and(|resets_at| resets_at <= now)
            || (window.used_percent.is_finite() && window.used_percent < NEAR_LIMIT_PERCENT)
    })
}

fn usage_is_tied(first: &AccountLimits, second: &AccountLimits, now: i64) -> bool {
    if !has_comparable_usage(first, now) || !has_comparable_usage(second, now) {
        return false;
    }
    let usage = |limits: &AccountLimits| -> std::collections::BTreeMap<String, f64> {
        let mut result: std::collections::BTreeMap<String, f64> = std::collections::BTreeMap::new();
        for window in &limits.windows {
            if window
                .resets_at
                .as_deref()
                .and_then(epoch_ms)
                .is_some_and(|resets_at| resets_at <= now)
            {
                continue;
            }
            let floored = window.used_percent.floor();
            let value = if floored.is_nan() {
                floored
            } else {
                floored.max(0.0)
            };
            let entry = result.entry(window.id.clone()).or_insert(0.0);
            if entry.is_nan() || value.is_nan() {
                *entry = f64::NAN;
            } else if value > *entry {
                *entry = value;
            }
        }
        result
    };
    let first_usage = usage(first);
    let second_usage = usage(second);
    let ids: std::collections::BTreeSet<&String> =
        first_usage.keys().chain(second_usage.keys()).collect();
    ids.into_iter().all(|id| {
        let first_value = first_usage.get(id).copied().unwrap_or(0.0);
        let second_value = second_usage.get(id).copied().unwrap_or(0.0);
        (first_value - second_value).abs() <= WEEKLY_TIE_MAX_PERCENTAGE_POINTS
    })
}

/// A window scoped to a model family counts only for a request on that family (senpi#6970).
fn window_applies(
    window: &crate::subscription_limits::limit_windows::LimitWindow,
    model: Option<&str>,
) -> bool {
    let family = crate::subscription_limits::limit_windows::window_model(window);
    family.is_none_or(|family| {
        model.is_some_and(|model| {
            crate::credential_pool::model_scope::model_block_applies(family, model)
        })
    })
}

fn prefer_earlier_weekly_reset<T: NamedSlot>(
    ordered: Vec<T>,
    provider: &str,
    limits: &[AccountLimits],
    now: i64,
    model: Option<&str>,
) -> Vec<T> {
    if ordered.len() < 2 {
        return ordered;
    }
    // A window scoped to a model family counts only for a request on that family (senpi#6970).
    let scoped: Vec<AccountLimits> = limits
        .iter()
        .filter(|limit| limit.provider == provider)
        .map(|limit| AccountLimits {
            windows: limit
                .windows
                .iter()
                .filter(|window| window_applies(window, model))
                .cloned()
                .collect(),
            ..limit.clone()
        })
        .collect();
    let first_limits = fresh_limits(
        scoped
            .iter()
            .find(|limit| limit.account == ordered[0].slot_name()),
        now,
    );
    let second_limits = fresh_limits(
        scoped
            .iter()
            .find(|limit| limit.account == ordered[1].slot_name()),
        now,
    );
    let (Some(first_limits), Some(second_limits)) = (first_limits, second_limits) else {
        return ordered;
    };
    if !usage_is_tied(first_limits, second_limits, now) {
        return ordered;
    }
    let (Some(first_capacity), Some(second_capacity)) = (
        weekly_capacity(first_limits, now),
        weekly_capacity(second_limits, now),
    ) else {
        return ordered;
    };
    if second_capacity.resets_at >= first_capacity.resets_at
        || second_capacity.resets_at > now + WEEKLY_TIE_EARLY_RESET_MS
    {
        return ordered;
    }
    let mut ordered = ordered;
    ordered.swap(0, 1);
    ordered
}

/// Reported usage is a preference, not a block. The normal order is kept when no account has headroom, and windows
/// that have already reset or whose reading has expired are ignored. The preferred account leads the order; the
/// headroom memory only breaks the tie among accounts with headroom when the order's own first account has none, so
/// the user's order and a failover's choice always win (senpi#5100).
pub fn prefer_headroom<T: NamedSlot + Clone>(
    ordered: &[T],
    preference: &HeadroomPreference,
) -> Vec<T> {
    let mut normal = ordered.to_vec();
    lead_with(&mut normal, preference.preferred_account.as_deref());
    let near_limit: Vec<&str> = preference
        .limits
        .iter()
        .filter(|limit| {
            limit.provider == preference.provider
                && limit.windows.iter().any(|window| {
                    window_applies(window, preference.model.as_deref())
                        && window.used_percent >= NEAR_LIMIT_PERCENT
                        && window_still_live(
                            window.resets_at.as_deref(),
                            &limit.reported_at,
                            preference.now,
                        )
                })
        })
        .map(|limit| limit.account.as_str())
        .collect();
    let mut with_headroom: Vec<T> = normal
        .iter()
        .filter(|account| !near_limit.contains(&account.slot_name()))
        .cloned()
        .collect();
    let selected = if with_headroom.is_empty() {
        normal
    } else if first_name(with_headroom.as_slice()) == first_name(normal.as_slice()) {
        with_headroom
    } else {
        lead_with(&mut with_headroom, preference.headroom_memory.as_deref());
        with_headroom
    };
    let preferred_found = preference
        .preferred_account
        .as_deref()
        .is_some_and(|name| ordered.iter().any(|account| account.slot_name() == name));
    if preference.weekly_reset_tie_break && !preferred_found {
        prefer_earlier_weekly_reset(
            selected,
            &preference.provider,
            &preference.limits,
            preference.now,
            preference.model.as_deref(),
        )
    } else {
        selected
    }
}

fn first_name<T: NamedSlot>(accounts: &[T]) -> Option<&str> {
    accounts.first().map(|account| account.slot_name())
}

fn lead_with<T: NamedSlot>(accounts: &mut Vec<T>, name: Option<&str>) {
    let Some(index) = name.and_then(|name| {
        accounts
            .iter()
            .position(|account| account.slot_name() == name)
    }) else {
        return;
    };
    let account = accounts.remove(index);
    accounts.insert(0, account);
}

/// The process-wide state a pick reads: the reported usage and the round-robin turns. Tests pass their own.
#[derive(Clone, Copy)]
pub struct SelectionState<'a> {
    pub limits: &'a SubscriptionLimitStore,
    pub turns: &'a RoundRobinState,
}

impl SelectionState<'static> {
    pub fn process() -> Self {
        Self {
            limits: subscription_limits(),
            turns: round_robin_state(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subscription_limits::limit_windows::LimitWindow;

    const NOW: i64 = 1_793_318_400_000;
    const HOUR_MS: i64 = 3_600_000;

    #[derive(Debug, Clone, PartialEq)]
    struct Account(&'static str);

    impl NamedSlot for Account {
        fn slot_name(&self) -> &str {
            self.0
        }
    }

    fn accounts(names: &[&'static str]) -> Vec<Account> {
        names.iter().copied().map(Account).collect()
    }

    fn names(accounts: &[Account]) -> Vec<&'static str> {
        accounts.iter().map(|account| account.0).collect()
    }

    fn iso(ms: i64) -> String {
        chrono::DateTime::from_timestamp_millis(ms)
            .expect("time")
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    fn reading(
        account: &str,
        used_percent: f64,
        resets_at: Option<i64>,
        reported_at: i64,
    ) -> AccountLimits {
        AccountLimits {
            provider: "p".into(),
            account: account.into(),
            windows: vec![LimitWindow {
                id: "quota".into(),
                label: "5h".into(),
                window_minutes: None,
                used_percent,
                resets_at: resets_at.map(iso),
            }],
            reported_at: iso(reported_at),
            window_reported_at: None,
            plan: None,
            codex_plan_allowed: false,
            error: None,
        }
    }

    fn preference(limits: Vec<AccountLimits>) -> HeadroomPreference {
        HeadroomPreference {
            provider: "p".into(),
            limits,
            now: NOW,
            ..HeadroomPreference::default()
        }
    }

    fn near_limit(names: &[&str]) -> HeadroomPreference {
        preference(
            names
                .iter()
                .map(|name| reading(name, 95.0, None, NOW))
                .collect(),
        )
    }

    fn first_after_headroom(ordered: &[Account], reading: AccountLimits) -> &'static str {
        names(&prefer_headroom(ordered, &preference(vec![reading])))[0]
    }

    #[test]
    fn each_strategy_orders_from_its_own_base_and_keeps_the_users_order_first() {
        let stored = accounts(&["alpha", "beta", "gamma"]);
        let ranked = accounts(&["gamma", "alpha", "beta"]);
        let order = vec!["beta".to_owned()];
        let order = Some(order.as_slice());
        let ordered =
            |strategy, offset| names(&order_accounts(&stored, &ranked, order, strategy, offset));
        assert_eq!(
            ordered(AccountStrategy::CacheAffine, 0),
            ["beta", "gamma", "alpha"]
        );
        assert_eq!(
            ordered(AccountStrategy::FillFirst, 0),
            ["beta", "alpha", "gamma"]
        );
        assert_eq!(
            ordered(AccountStrategy::RoundRobin, 1),
            ["alpha", "gamma", "beta"]
        );
        assert_eq!(
            ordered(AccountStrategy::RoundRobin, 5),
            ["gamma", "beta", "alpha"]
        );
        assert!(
            order_accounts::<Account>(&[], &[], None, AccountStrategy::RoundRobin, 3).is_empty()
        );
    }

    #[test]
    fn a_strategy_parses_from_its_three_names_and_anything_else_names_the_field() {
        assert_eq!(parse_account_strategy(None, "f"), Ok(None));
        assert_eq!(
            parse_account_strategy(Some(&Value::from("round-robin")), "f"),
            Ok(Some(AccountStrategy::RoundRobin))
        );
        for invalid in [Value::from("random"), Value::Null, Value::from(7)] {
            let error = parse_account_strategy(Some(&invalid), "field.accountStrategy")
                .expect_err("invalid strategy");
            assert!(
                error.starts_with("field.accountStrategy must be"),
                "{error}"
            );
        }
    }

    #[test]
    fn an_account_near_its_limit_is_skipped_unless_every_account_is() {
        let ordered = accounts(&["alpha", "beta", "gamma"]);
        assert_eq!(
            names(&prefer_headroom(&ordered, &near_limit(&["alpha"]))),
            ["beta", "gamma"]
        );
        assert_eq!(
            names(&prefer_headroom(
                &ordered,
                &near_limit(&["alpha", "beta", "gamma"])
            )),
            ["alpha", "beta", "gamma"]
        );
        let other_provider = HeadroomPreference {
            provider: "q".into(),
            ..near_limit(&["alpha"])
        };
        assert_eq!(
            names(&prefer_headroom(&ordered, &other_provider)),
            ["alpha", "beta", "gamma"]
        );
    }

    #[test]
    fn a_reset_window_or_a_day_old_reading_without_a_reset_stops_counting() {
        let ordered = accounts(&["alpha", "beta"]);
        for (reading, first) in [
            (
                reading("alpha", 99.0, Some(NOW - 1), NOW - HOUR_MS),
                "alpha",
            ),
            (
                reading("alpha", 99.0, Some(NOW + HOUR_MS), NOW - 48 * HOUR_MS),
                "beta",
            ),
            (reading("alpha", 99.0, None, NOW - 25 * HOUR_MS), "alpha"),
            (reading("alpha", 99.0, None, NOW - 23 * HOUR_MS), "beta"),
            (reading("alpha", 94.9, None, NOW), "alpha"),
        ] {
            assert_eq!(first_after_headroom(&ordered, reading), first);
        }
    }

    #[test]
    fn the_preferred_account_leads_and_the_memory_only_breaks_a_headroom_tie() {
        let ordered = accounts(&["alpha", "beta", "gamma"]);
        let held = HeadroomPreference {
            preferred_account: Some("gamma".into()),
            headroom_memory: Some("beta".into()),
            ..preference(Vec::new())
        };
        assert_eq!(
            names(&prefer_headroom(&ordered, &held)),
            ["gamma", "alpha", "beta"]
        );
        let first_near = HeadroomPreference {
            headroom_memory: Some("gamma".into()),
            ..preference(vec![reading("alpha", 99.0, None, NOW)])
        };
        assert_eq!(
            names(&prefer_headroom(&ordered, &first_near)),
            ["gamma", "beta"]
        );
        let first_free = HeadroomPreference {
            headroom_memory: Some("gamma".into()),
            ..preference(vec![reading("beta", 99.0, None, NOW)])
        };
        assert_eq!(
            names(&prefer_headroom(&ordered, &first_free)),
            ["alpha", "gamma"]
        );
    }

    /// senpi#9060: a near-limit weekly model window only moves the pick for that model family.
    #[test]
    fn a_model_scoped_window_prefers_a_spare_only_for_the_requested_family() {
        let ordered = accounts(&["alpha", "beta"]);
        let scoped = AccountLimits {
            provider: "p".into(),
            account: "alpha".into(),
            windows: vec![LimitWindow {
                id: "claude:7d_fable".into(),
                label: "7d fable".into(),
                window_minutes: Some(10080),
                used_percent: 100.0,
                resets_at: Some(iso(NOW + HOUR_MS)),
            }],
            reported_at: iso(NOW),
            window_reported_at: None,
            plan: None,
            codex_plan_allowed: false,
            error: None,
        };
        let choose = |model: Option<&str>| {
            let preference = HeadroomPreference {
                model: model.map(str::to_owned),
                ..preference(vec![scoped.clone()])
            };
            names(&prefer_headroom(&ordered, &preference))[0]
        };
        assert_eq!(
            [
                choose(Some("claude-opus-5-5")),
                choose(Some("claude-fable-5-2")),
                choose(None),
            ],
            ["alpha", "beta", "alpha"]
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn weekly_reading(
        account: &str,
        used_percent: f64,
        reset_hours: i64,
        read_age_minutes: i64,
        scoped: Option<(f64, i64)>,
        short: Option<(f64, i64)>,
    ) -> AccountLimits {
        let mut windows = vec![LimitWindow {
            id: "claude:7d".into(),
            label: "7d".into(),
            window_minutes: Some(10_080),
            used_percent,
            resets_at: Some(iso(NOW + reset_hours * 3_600_000)),
        }];
        if let Some((used, hours)) = scoped {
            windows.push(LimitWindow {
                id: "claude:7d_opus".into(),
                label: "7d opus".into(),
                window_minutes: Some(10_080),
                used_percent: used,
                resets_at: Some(iso(NOW + hours * 3_600_000)),
            });
        }
        if let Some((used, hours)) = short {
            windows.push(LimitWindow {
                id: "claude:5h".into(),
                label: "5h".into(),
                window_minutes: Some(300),
                used_percent: used,
                resets_at: Some(iso(NOW + hours * 3_600_000)),
            });
        }
        AccountLimits {
            provider: "p".into(),
            account: account.into(),
            windows,
            reported_at: iso(NOW - read_age_minutes * 60_000),
            window_reported_at: None,
            plan: None,
            codex_plan_allowed: false,
            error: None,
        }
    }

    fn weekly_tie_break(ordered: &[Account], limits: Vec<AccountLimits>) -> Vec<&'static str> {
        let preference = HeadroomPreference {
            weekly_reset_tie_break: true,
            ..preference(limits)
        };
        names(&prefer_headroom(ordered, &preference))
    }

    fn weekly_tie_break_for_model(
        ordered: &[Account],
        limits: Vec<AccountLimits>,
        model: &str,
    ) -> Vec<&'static str> {
        let preference = HeadroomPreference {
            model: Some(model.to_owned()),
            weekly_reset_tie_break: true,
            ..preference(limits)
        };
        names(&prefer_headroom(ordered, &preference))
    }

    #[test]
    fn weekly_reset_tie_break_swaps_only_the_first_two_at_the_boundaries() {
        let ordered = accounts(&["alpha", "beta", "gamma"]);
        assert_eq!(
            weekly_tie_break(
                &ordered,
                vec![
                    weekly_reading("alpha", 40.0, 48, 0, None, None),
                    weekly_reading("beta", 45.0, 24, 0, None, None),
                    weekly_reading("gamma", 40.0, 1, 0, None, None),
                ]
            ),
            ["beta", "alpha", "gamma"]
        );
        let first = |limits: Vec<AccountLimits>| weekly_tie_break(&ordered, limits)[0];
        assert_eq!(
            first(vec![
                weekly_reading("alpha", 40.9, 48, 0, None, None),
                weekly_reading("beta", 46.1, 24, 0, None, None),
            ]),
            "alpha"
        );
        assert_eq!(
            first(vec![
                weekly_reading("alpha", 40.0, 48, 15, None, None),
                weekly_reading("beta", 45.0, 24, 15, None, None),
            ]),
            "beta"
        );
        assert_eq!(
            first(vec![
                weekly_reading("alpha", 40.0, 48, 16, None, None),
                weekly_reading("beta", 45.0, 24, 16, None, None),
            ]),
            "alpha"
        );
        assert_eq!(
            first(vec![
                weekly_reading("alpha", 40.0, 48, -1, None, None),
                weekly_reading("beta", 45.0, 24, -1, None, None),
            ]),
            "beta"
        );
        assert_eq!(
            first(vec![
                weekly_reading("alpha", 40.0, 24, 0, None, None),
                weekly_reading("beta", 45.0, 24, 0, None, None),
            ]),
            "alpha"
        );
        assert_eq!(
            first(vec![
                weekly_reading("alpha", 40.0, 48, 0, None, None),
                weekly_reading("beta", 45.0, 25, 0, None, None),
            ]),
            "alpha"
        );
    }

    #[test]
    fn weekly_reset_tie_break_uses_highest_weekly_window_and_every_live_window() {
        let ordered = accounts(&["alpha", "beta"]);
        let first_for_model = |limits: Vec<AccountLimits>, model: &str| {
            weekly_tie_break_for_model(&ordered, limits, model)[0]
        };
        assert_eq!(
            first_for_model(
                vec![
                    weekly_reading("alpha", 20.0, 20, 0, Some((50.0, 20)), None),
                    weekly_reading("beta", 20.0, 20, 0, Some((54.0, 2)), None),
                ],
                "claude-opus-5-5"
            ),
            "beta"
        );
        // Another model family's weekly window does not count (senpi#6970).
        assert_eq!(
            first_for_model(
                vec![
                    weekly_reading("alpha", 20.0, 20, 0, Some((50.0, 20)), None),
                    weekly_reading("beta", 20.0, 20, 0, Some((54.0, 2)), None),
                ],
                "claude-sonnet-5-5"
            ),
            "alpha"
        );
        // A scoped window counts when the scopes reset together: the account window decides then.
        assert_eq!(
            first_for_model(
                vec![
                    weekly_reading("alpha", 50.0, 48, 0, Some((50.0, 20)), None),
                    weekly_reading("beta", 50.0, 24, 0, Some((50.0, 2)), None),
                ],
                "claude-opus-5-5"
            ),
            "beta"
        );
        let first = |limits: Vec<AccountLimits>| weekly_tie_break(&ordered, limits)[0];
        assert_eq!(
            first(vec![
                weekly_reading("alpha", 40.0, 48, 0, None, Some((80.0, -1))),
                weekly_reading("beta", 45.0, 24, 0, None, Some((5.0, 1))),
            ]),
            "beta"
        );
        assert_eq!(
            first(vec![
                weekly_reading("alpha", 40.0, 20, 0, None, Some((10.0, 1))),
                weekly_reading("beta", 45.0, 2, 0, None, Some((60.0, 1))),
            ]),
            "alpha"
        );
    }

    #[test]
    fn a_stale_weekly_window_is_not_refreshed_by_a_newer_short_window() {
        let store = crate::subscription_limits::limit_store::SubscriptionLimitStore::new();
        let windows = |weekly_reset_hours: i64, short_percent: f64| {
            vec![
                LimitWindow {
                    id: "claude:7d".into(),
                    label: "7d".into(),
                    window_minutes: Some(10_080),
                    used_percent: 40.0,
                    resets_at: Some(iso(NOW + weekly_reset_hours * HOUR_MS)),
                },
                LimitWindow {
                    id: "claude:5h".into(),
                    label: "5h".into(),
                    window_minutes: Some(300),
                    used_percent: short_percent,
                    resets_at: Some(iso(NOW + 3 * HOUR_MS)),
                },
            ]
        };
        let ordered = accounts(&["alpha", "beta"]);
        let at = |ms: i64| {
            chrono::DateTime::from_timestamp_millis(ms)
                .expect("instant")
                .with_timezone(&chrono::Utc)
        };
        store.record("p", "alpha", &windows(48, 10.0), at(NOW));
        store.record("p", "beta", &windows(12, 10.0), at(NOW));
        let snapshot = || store.snapshot();
        assert_eq!(
            names(&prefer_headroom(
                &ordered,
                &HeadroomPreference {
                    weekly_reset_tie_break: true,
                    now: NOW + 60_000,
                    ..preference(snapshot())
                }
            ))[0],
            "beta",
            "control: a fresh tied weekly reading prefers the earlier reset"
        );
        assert_eq!(
            names(&prefer_headroom(
                &ordered,
                &HeadroomPreference {
                    weekly_reset_tie_break: true,
                    now: NOW + 60 * 60_000,
                    ..preference(snapshot())
                }
            ))[0],
            "alpha",
            "guard: the hour-old weekly reading keeps the order"
        );
        // Only the five-hour window is reported afresh: the weekly readings are still an hour old.
        for account in ["alpha", "beta"] {
            store.record(
                "p",
                account,
                &[LimitWindow {
                    id: "claude:5h".into(),
                    label: "5h".into(),
                    window_minutes: Some(300),
                    used_percent: 12.0,
                    resets_at: Some(iso(NOW + 60 * 60_000 + 3 * HOUR_MS)),
                }],
                at(NOW + 60 * 60_000),
            );
        }
        assert_eq!(
            names(&prefer_headroom(
                &ordered,
                &HeadroomPreference {
                    weekly_reset_tie_break: true,
                    now: NOW + 61 * 60_000,
                    ..preference(snapshot())
                }
            ))[0],
            "alpha",
            "the weekly readings are still 61 minutes old"
        );
    }

    #[test]
    fn weekly_reset_tie_break_preserves_order_for_guarded_cases() {
        let ordered = accounts(&["alpha", "beta", "gamma"]);
        let first = |limits: Vec<AccountLimits>| weekly_tie_break(&ordered, limits)[0];
        assert_eq!(
            first(vec![
                weekly_reading("alpha", 40.0, 20, 16, None, None),
                weekly_reading("beta", 45.0, 2, 0, None, None),
            ]),
            "alpha"
        );
        assert_eq!(
            first(vec![
                weekly_reading("alpha", 40.0, 20, 0, None, None),
                weekly_reading("beta", 45.0, -1, 0, None, None),
            ]),
            "alpha"
        );
        assert_eq!(
            first(vec![weekly_reading("beta", 45.0, 2, 0, None, None)]),
            "alpha"
        );
        assert_eq!(
            first(vec![
                weekly_reading("alpha", 90.0, 20, 0, None, None),
                weekly_reading("beta", 95.0, 2, 0, None, None),
            ]),
            "alpha"
        );
        assert_eq!(
            first(vec![
                weekly_reading("alpha", 96.0, 48, 0, None, None),
                weekly_reading("beta", 97.0, 2, 0, None, None),
                weekly_reading("gamma", 98.0, 1, 0, None, None),
            ]),
            "alpha"
        );
        let swap_limits = vec![
            weekly_reading("alpha", 40.0, 48, 0, None, None),
            weekly_reading("beta", 45.0, 2, 0, None, None),
        ];
        let preferred = HeadroomPreference {
            preferred_account: Some("alpha".into()),
            weekly_reset_tie_break: true,
            ..preference(swap_limits.clone())
        };
        assert_eq!(names(&prefer_headroom(&ordered, &preferred))[0], "alpha");
        assert_eq!(
            names(&prefer_headroom(&ordered, &preference(swap_limits)))[0],
            "alpha"
        );
    }
}
