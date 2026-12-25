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
                    let family = crate::subscription_limits::limit_windows::window_model(window);
                    let applies = family.is_none_or(|family| {
                        preference.model.as_deref().is_some_and(|model| {
                            crate::credential_pool::model_scope::model_block_applies(family, model)
                        })
                    });
                    applies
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
    if with_headroom.is_empty() {
        return normal;
    }
    if first_name(with_headroom.as_slice()) == first_name(normal.as_slice()) {
        return with_headroom;
    }
    lead_with(&mut with_headroom, preference.headroom_memory.as_deref());
    with_headroom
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
}
