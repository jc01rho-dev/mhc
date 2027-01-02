use crate::accounts::AccountSlot;
use crate::provider_id::ANTHROPIC_SUBSCRIPTION_PROVIDER_ID as PROVIDER;
use maho_core::credential_pool::selection_order::{
    AccountStrategy, HeadroomPreference, SelectionState, order_accounts, prefer_headroom,
};
use sha2::{Digest, Sha256};
pub const DEFAULT_AFFINITY_KEY: &str = "claude-sdk-oauth-default";
#[derive(Default)]
pub struct AffinityOptions<'a> {
    pub affinity_key: Option<&'a str>,
    pub session_id: Option<&'a str>,
    pub pinned_account: Option<&'a str>,
    /// Where `pinned_account` came from, so guidance for an unusable pin says where to change it.
    pub pin_source: Option<PinSource>,
    /// With `false`, only one account may serve (senpi#3465).
    pub account_fallback: Option<bool>,
    /// The account this session's SDK transcript lives under; kept while it can serve (senpi#2891).
    pub preferred_account: Option<&'a str>,
    /// The user's account order (senpi#3591): tried after the pin and the session's own account, before HRW.
    pub account_order: Option<&'a [String]>,
    /// How a new session picks its account (omo#10146); `None` is cache-affine.
    pub account_strategy: Option<AccountStrategy>,
    /// For new sessions only, prefer a similarly used weekly window that resets within 24 hours (senpi#6824).
    pub weekly_reset_tie_break: Option<bool>,
    /// The requested model; an account blocked only for another model stays eligible for it (senpi#2555).
    pub model: Option<&'a str>,
}
/// The origin of an account pin, highest precedence first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinSource {
    Cli,
    Settings,
    Stored,
}
/// The one account a request may use when account fallback is off.
#[derive(Clone, Debug, PartialEq)]
pub struct UnavailableAccount {
    pub name: String,
    pub configured: bool,
    /// Set when the account is a pin: a CLI or settings pin outranks `/claude-account pin`.
    pub pinned_by: Option<PinSource>,
}
#[derive(Debug, PartialEq)]
pub struct AllAccountsBlockedError {
    pub soonest_unblock_at: Option<f64>,
    pub block_reason: Option<&'static str>,
    pub unavailable_account: Option<UnavailableAccount>,
    /// The requested model when a usage limit on that model, not the accounts, is what blocks it somewhere.
    pub limited_model: Option<String>,
    /// When the pool waits only on rate limits, the soonest of them; else `None` (senpi#3975). Accounts out for
    /// billing, organization, or authentication cannot serve until someone acts, so they are not counted; every other
    /// account must be rate-limited (account-wide or on the requested model), and an unknown block is not a rate
    /// limit. A billing deadline is a re-probe time, never the pool's reset.
    pub rate_limited_until: Option<f64>,
    /// Every candidate's state, so the diagnostic names each account and its block (senpi#8286).
    pub accounts: Box<[BlockedAccountState]>,
}

/// One pool member when the pool refused: why it is out, and until when (absent: until a new login).
#[derive(Debug, Clone, PartialEq)]
pub struct BlockedAccountState {
    pub name: String,
    pub reason: String,
    pub until: Option<f64>,
}
impl std::fmt::Display for AllAccountsBlockedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let (Some(model), Some(at)) = (&self.limited_model, self.soonest_unblock_at) {
            return write!(
                f,
                "All Anthropic Subscription accounts have hit the usage limit for model {model} until {}.",
                crate::model_blocks::iso_ms(at)
            );
        }
        match self.soonest_unblock_at {
            None => f.write_str("All Anthropic Subscription accounts are blocked until re-login."),
            Some(at) => {
                let date =
                    chrono::DateTime::from_timestamp_millis(at as i64).ok_or(std::fmt::Error)?;
                write!(
                    f,
                    "All Anthropic Subscription accounts are blocked until {}.",
                    date.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                )
            }
        }
    }
}
impl std::error::Error for AllAccountsBlockedError {}
pub fn get_affinity_key<'a>(options: &AffinityOptions<'a>) -> &'a str {
    options
        .affinity_key
        .or(options.session_id)
        .unwrap_or(DEFAULT_AFFINITY_KEY)
}
fn score(key: &str, name: &str) -> u64 {
    let mut hash = Sha256::new();
    hash.update(key.as_bytes());
    hash.update([0]);
    hash.update(name.as_bytes());
    let digest = hash.finalize();
    u64::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ])
}
pub fn rendezvous_order(key: &str, accounts: &[AccountSlot]) -> Vec<AccountSlot> {
    let mut ranked: Vec<_> = accounts
        .iter()
        .map(|account| (score(key, &account.name), account))
        .collect();
    ranked.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    ranked
        .into_iter()
        .map(|(_, account)| account.clone())
        .collect()
}
fn is_account_blocked(account: &AccountSlot, now: f64) -> bool {
    account.blocked_until.is_some_and(|until| until > now)
}
/// Whether the account cannot serve `model` now: an account-level block or a live block on that model.
pub fn is_blocked_for(account: &AccountSlot, now: f64, model: Option<&str>) -> bool {
    is_account_blocked(account, now)
        || crate::model_blocks::active_model_block_until(account.model_blocks.as_ref(), model, now)
            .is_some()
}
/// The strategy's order (omo#10146): the user's stored order first, then HRW for cache-affine or the stored accounts
/// (rotated by the round-robin turn) for the others.
fn strategy_order(
    accounts: &[AccountSlot],
    options: &AffinityOptions<'_>,
    round_robin_offset: usize,
) -> Vec<AccountSlot> {
    order_accounts(
        accounts,
        &rendezvous_order(get_affinity_key(options), accounts),
        options.account_order,
        options.account_strategy.unwrap_or_default(),
        round_robin_offset,
    )
}
pub fn clear_expired_blocks(accounts: &[AccountSlot], now: f64) -> Vec<AccountSlot> {
    accounts
        .iter()
        .map(|account| {
            let mut account = account.clone();
            if account.block_reason.is_some()
                && account.blocked_until.is_none_or(|until| until <= now)
            {
                account.blocked_until = None;
                account.block_reason = None;
                account.blocked_at = None;
            }
            account.model_blocks =
                crate::model_blocks::prune_model_blocks(account.model_blocks.as_ref(), now, None);
            account
        })
        .collect()
}
/// A usable pin wins; otherwise the usable accounts in strategy order, led by the preferred account and preferring
/// accounts whose reported usage has headroom (omo#9234).
fn select_unblocked(
    state: SelectionState<'_>,
    accounts: &[AccountSlot],
    options: &AffinityOptions<'_>,
    now: f64,
    round_robin_offset: usize,
) -> Option<AccountSlot> {
    if let Some(pin) = accounts
        .iter()
        .find(|a| Some(a.name.as_str()) == options.pinned_account)
        && !is_blocked_for(pin, now, options.model)
    {
        return Some(pin.clone());
    }
    let usable: Vec<AccountSlot> = strategy_order(accounts, options, round_robin_offset)
        .into_iter()
        .filter(|a| !is_blocked_for(a, now, options.model))
        .collect();
    prefer_headroom(
        &usable,
        &HeadroomPreference {
            model: options.model.map(str::to_owned),
            provider: PROVIDER.to_owned(),
            limits: state.limits.snapshot(),
            now: now as i64,
            preferred_account: options.preferred_account.map(str::to_owned),
            headroom_memory: None,
            weekly_reset_tie_break: options.weekly_reset_tie_break == Some(true)
                && options.account_order.is_none_or(|order| order.is_empty()),
        },
    )
    .into_iter()
    .next()
}
fn unblock_at(account: &AccountSlot, now: f64, model: Option<&str>) -> Option<f64> {
    let account_until = account.blocked_until.filter(|until| *until > now);
    let model_until =
        crate::model_blocks::active_model_block_until(account.model_blocks.as_ref(), model, now);
    match (account_until, model_until) {
        (Some(a), Some(m)) => Some(a.max(m)),
        (a, m) => a.or(m),
    }
}
/// Account blocks that need the user (top-up, organization access, a new login), not a wait.
const OUT_OF_POOL_REASONS: [&str; 3] = ["billing", "org_not_allowed", "auth_error"];

/// Whether a block needs the user to act: its deadline is a re-probe time, never when the account is back.
pub fn is_user_action_block(reason: &str) -> bool {
    OUT_OF_POOL_REASONS.contains(&reason)
}
fn pool_rate_limited_until(accounts: &[AccountSlot], now: f64, model: Option<&str>) -> Option<f64> {
    let mut resets = Vec::new();
    for account in accounts {
        let blocked = is_account_blocked(account, now);
        let reason = account.block_reason.as_deref();
        if blocked && reason.is_some_and(|reason| OUT_OF_POOL_REASONS.contains(&reason)) {
            continue;
        }
        let rate_limited = if blocked {
            reason == Some("rate_limit")
        } else {
            crate::model_blocks::active_model_block_until(account.model_blocks.as_ref(), model, now)
                .is_some()
        };
        let until = unblock_at(account, now, model)?;
        if !rate_limited {
            return None;
        }
        resets.push(until);
    }
    resets.into_iter().min_by(f64::total_cmp)
}
/// Selects a pinned, resident, or strategy-ranked account; only round-robin holds a distribution cursor.
pub fn select_account(
    accounts: &[AccountSlot],
    options: &AffinityOptions<'_>,
    now: f64,
) -> Result<AccountSlot, AllAccountsBlockedError> {
    select_account_in(SelectionState::process(), accounts, options, now)
}
/// [`select_account`] against explicit reported usage and round-robin turns.
pub fn select_account_in(
    state: SelectionState<'_>,
    accounts: &[AccountSlot],
    requested: &AffinityOptions<'_>,
    now: f64,
) -> Result<AccountSlot, AllAccountsBlockedError> {
    // A request without an affinity key takes a fresh turn; a pinned request or one with account fallback off reads
    // the cursor without taking a turn (senpi#5100).
    let turn_key = requested.affinity_key.or(requested.session_id);
    let round_robin =
        (requested.account_strategy == Some(AccountStrategy::RoundRobin)).then(|| {
            if requested.pinned_account.is_some() || requested.account_fallback == Some(false) {
                state.turns.peek(PROVIDER, turn_key)
            } else {
                state.turns.session(PROVIDER, turn_key)
            }
        });
    let held = round_robin.as_ref().and_then(|turn| turn.account());
    let options = &AffinityOptions {
        preferred_account: requested.preferred_account.or(held.as_deref()),
        ..*requested
    };
    let offset = round_robin.as_ref().map_or(0, |turn| turn.offset);
    let mut candidates = accounts;
    let single: Vec<AccountSlot>;
    let mut unavailable_account = None;
    if options.account_fallback == Some(false) {
        let name = options
            .pinned_account
            .or(options.preferred_account)
            .map(str::to_owned)
            .or_else(|| {
                strategy_order(accounts, options, offset)
                    .first()
                    .map(|a| a.name.clone())
            });
        single = accounts
            .iter()
            .filter(|a| Some(&a.name) == name.as_ref())
            .cloned()
            .collect();
        if let Some(name) = name {
            unavailable_account = Some(UnavailableAccount {
                configured: !single.is_empty(),
                pinned_by: options.pinned_account.and(options.pin_source),
                name,
            });
        }
        candidates = &single;
    }
    // A stale persisted rate-limit entry must not dead-end the pool: retry once against the cleared view. The
    // selected account is held on the round-robin turn; a peeked turn is a copy, so a pinned pick never replaces
    // the account the session's next turn starts on.
    select_unblocked(state, candidates, options, now, offset)
        .or_else(|| {
            let cleared = clear_expired_blocks(candidates, now);
            select_unblocked(state, &cleared, options, now, offset)
        })
        .inspect(|selected| {
            if let Some(turn) = &round_robin {
                turn.hold(&selected.name);
            }
        })
        .ok_or_else(|| AllAccountsBlockedError {
            soonest_unblock_at: candidates
                .iter()
                .filter_map(|a| unblock_at(a, now, options.model))
                .min_by(f64::total_cmp),
            limited_model: candidates
                .iter()
                .any(|a| {
                    !is_account_blocked(a, now)
                        && crate::model_blocks::active_model_block_until(
                            a.model_blocks.as_ref(),
                            options.model,
                            now,
                        )
                        .is_some()
                })
                .then(|| options.model.map(str::to_owned))
                .flatten(),
            block_reason: candidates
                .iter()
                .all(|a| a.block_reason.as_deref() == Some("auth_error"))
                .then_some("auth_error"),
            unavailable_account,
            rate_limited_until: pool_rate_limited_until(candidates, now, options.model),
            accounts: candidates
                .iter()
                .map(|account| BlockedAccountState {
                    name: account.name.clone(),
                    reason: account
                        .block_reason
                        .clone()
                        .unwrap_or_else(|| "blocked".into()),
                    until: account.blocked_until,
                })
                .collect(),
        })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::AccountSource;
    use maho_core::credential_pool::round_robin_state::RoundRobinState;
    use maho_core::subscription_limits::limit_store::SubscriptionLimitStore;
    use maho_core::subscription_limits::limit_windows::LimitWindow;
    /// 2026-10-30T00:00:00Z, the clock senpi's omo#10146 and omo#9234 regressions pin.
    const NOW: f64 = 1_793_318_400_000.0;
    const HOUR_MS: f64 = 3_600_000.0;
    const STRATEGIES: [AccountStrategy; 3] = [
        AccountStrategy::CacheAffine,
        AccountStrategy::FillFirst,
        AccountStrategy::RoundRobin,
    ];
    /// Reported usage and round-robin turns of its own, so a selection never touches the process-wide ones.
    #[derive(Default)]
    struct Lane {
        limits: SubscriptionLimitStore,
        turns: RoundRobinState,
    }
    impl Lane {
        fn select(
            &self,
            accounts: &[AccountSlot],
            options: &AffinityOptions<'_>,
        ) -> Result<AccountSlot, AllAccountsBlockedError> {
            let state = SelectionState {
                limits: &self.limits,
                turns: &self.turns,
            };
            select_account_in(state, accounts, options, NOW)
        }
        fn choose(&self, accounts: &[AccountSlot], options: &AffinityOptions<'_>) -> String {
            self.select(accounts, options)
                .expect("an account serves")
                .name
        }
        fn report(&self, provider: &str, account: &str, windows: &[LimitWindow], reported_at: f64) {
            let reported_at =
                chrono::DateTime::from_timestamp_millis(reported_at as i64).expect("time");
            self.limits.record(provider, account, windows, reported_at);
        }
    }
    fn window(id: &str, used_percent: f64, resets_at: Option<f64>) -> LimitWindow {
        LimitWindow {
            id: id.into(),
            label: "5h".into(),
            window_minutes: None,
            used_percent,
            resets_at: resets_at.map(crate::model_blocks::iso_ms),
        }
    }
    fn slots(names: &[&str]) -> Vec<AccountSlot> {
        names
            .iter()
            .map(|name| AccountSlot {
                name: (*name).into(),
                ..Default::default()
            })
            .collect()
    }
    fn owned(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }
    fn with_blocked(accounts: &[AccountSlot], name: &str) -> Vec<AccountSlot> {
        accounts
            .iter()
            .cloned()
            .map(|mut account| {
                if account.name == name {
                    account.blocked_until = Some(NOW + 60_000.0);
                    account.block_reason = Some("rate_limit".into());
                }
                account
            })
            .collect()
    }
    fn strategy(account_strategy: AccountStrategy, session_id: &str) -> AffinityOptions<'_> {
        AffinityOptions {
            session_id: Some(session_id),
            account_strategy: Some(account_strategy),
            ..Default::default()
        }
    }
    /// omo#9234's Claude lane: alpha is the resident account, beta the next in the user's order.
    fn resident_choice(lane: &Lane, pinned: bool) -> String {
        let order = owned(&["alpha", "beta"]);
        lane.choose(
            &slots(&["alpha", "beta"]),
            &AffinityOptions {
                account_order: Some(order.as_slice()),
                preferred_account: Some("alpha"),
                pinned_account: pinned.then_some("alpha"),
                ..Default::default()
            },
        )
    }
    /// A lane whose usage reports `windows` for alpha, or for alpha and beta when `all`.
    fn reported(provider: &str, windows: &[LimitWindow], all: bool) -> Lane {
        let lane = Lane::default();
        let accounts: &[&str] = if all { &["alpha", "beta"] } else { &["alpha"] };
        for account in accounts {
            lane.report(provider, account, windows, NOW);
        }
        lane
    }
    fn accounts() -> Vec<AccountSlot> {
        ["alpha", "bravo", "charlie"]
            .map(|name| AccountSlot {
                name: name.into(),
                display_name: None,
                refresh: String::new(),
                access: String::new(),
                expires: 0.0,
                source: AccountSource::Login,
                blocked_until: None,
                block_reason: None,
                ..Default::default()
            })
            .into()
    }
    fn blocked_until(name: &str, until: f64, reason: &str) -> AccountSlot {
        AccountSlot {
            name: name.into(),
            blocked_until: Some(until),
            block_reason: Some(reason.into()),
            ..Default::default()
        }
    }
    fn reset_of(pool: &[AccountSlot], model: Option<&str>) -> Option<f64> {
        let options = AffinityOptions {
            model,
            ..Default::default()
        };
        select_account(pool, &options, 1.0)
            .unwrap_err()
            .rate_limited_until
    }
    #[test]
    fn weekly_reset_tie_break_swaps_new_sessions_only_without_stored_order() {
        let lane = Lane::default();
        let pool = slots(&["alpha", "beta"]);
        let weekly = |used: f64, hours: f64| LimitWindow {
            id: "claude:7d".into(),
            label: "7d".into(),
            window_minutes: Some(10_080),
            used_percent: used,
            resets_at: Some(crate::model_blocks::iso_ms(NOW + hours * HOUR_MS)),
        };
        lane.report(
            "anthropic-subscription",
            "alpha",
            &[weekly(40.0, 48.0)],
            NOW,
        );
        lane.report("anthropic-subscription", "beta", &[weekly(45.0, 2.0)], NOW);
        let options = |weekly_reset_tie_break: bool| AffinityOptions {
            session_id: Some("weekly"),
            account_strategy: Some(AccountStrategy::FillFirst),
            weekly_reset_tie_break: Some(weekly_reset_tie_break),
            ..Default::default()
        };
        assert_eq!(lane.choose(&pool, &options(false)), "alpha");
        assert_eq!(lane.choose(&pool, &options(true)), "beta");
        let stored = owned(&["alpha", "beta"]);
        let with_order = AffinityOptions {
            account_order: Some(stored.as_slice()),
            ..options(true)
        };
        assert_eq!(lane.choose(&pool, &with_order), "alpha");
        let preferred = AffinityOptions {
            preferred_account: Some("alpha"),
            ..options(true)
        };
        assert_eq!(lane.choose(&pool, &preferred), "alpha");
        let pinned = AffinityOptions {
            pinned_account: Some("alpha"),
            ..options(true)
        };
        assert_eq!(lane.choose(&pool, &pinned), "alpha");
        let empty: Vec<String> = Vec::new();
        let with_empty_order = AffinityOptions {
            account_order: Some(empty.as_slice()),
            ..options(true)
        };
        assert_eq!(lane.choose(&pool, &with_empty_order), "beta");
    }

    #[test]
    fn a_pool_waiting_only_on_rate_limits_reports_the_soonest_reset() {
        let pool = [
            blocked_until("a", 900.0, "rate_limit"),
            blocked_until("b", 400.0, "rate_limit"),
        ];
        assert_eq!(reset_of(&pool, None), Some(400.0));
    }
    #[test]
    fn billing_and_auth_accounts_are_not_waited_out_and_unknown_blocks_stay_unclassified() {
        let mixed = [
            blocked_until("limited", 900.0, "rate_limit"),
            blocked_until("billed", 100.0, "billing"),
            blocked_until("rejected", 50.0, "auth_error"),
        ];
        assert_eq!(reset_of(&mixed, None), Some(900.0));
        let billing_only = [
            blocked_until("a", 900.0, "billing"),
            blocked_until("b", 400.0, "billing"),
        ];
        assert_eq!(reset_of(&billing_only, None), None);
        let unknown = [AccountSlot {
            name: "a".into(),
            blocked_until: Some(900.0),
            ..Default::default()
        }];
        assert_eq!(reset_of(&unknown, None), None);
        let rate_limited_and_unknown = [
            blocked_until("a", 900.0, "rate_limit"),
            AccountSlot {
                name: "b".into(),
                blocked_until: Some(400.0),
                ..Default::default()
            },
        ];
        assert_eq!(reset_of(&rate_limited_and_unknown, None), None);
    }
    #[test]
    fn a_pool_limited_only_on_the_requested_model_reports_that_models_soonest_reset() {
        let mut pool = accounts();
        for (account, until) in pool.iter_mut().zip([500.0, 700.0, 600.0]) {
            account.model_blocks = Some(
                [(
                    "opus".to_owned(),
                    crate::model_blocks::ModelBlock {
                        blocked_until: until,
                    },
                )]
                .into(),
            );
        }
        assert_eq!(reset_of(&pool, Some("claude-opus-5")), Some(500.0));
    }
    #[test]
    fn mixed_blocks_are_not_classified_as_auth() {
        let mut pool = accounts();
        for account in &mut pool {
            account.blocked_until = Some(100.0);
        }
        pool[0].block_reason = Some("auth_error".into());
        assert_eq!(
            select_account(&pool, &Default::default(), 1.0)
                .unwrap_err()
                .block_reason,
            None
        );
        for account in &mut pool {
            account.block_reason = Some("auth_error".into());
        }
        assert_eq!(
            select_account(&pool, &Default::default(), 1.0)
                .unwrap_err()
                .block_reason,
            Some("auth_error")
        );
    }
    #[test]
    fn model_blocks_preferred_account_and_order_steer_selection() {
        let mut pool = accounts();
        pool[0].model_blocks = Some(
            [(
                "opus".to_owned(),
                crate::model_blocks::ModelBlock {
                    blocked_until: 500.0,
                },
            )]
            .into(),
        );
        let options = |model| AffinityOptions {
            pinned_account: Some("alpha"),
            model,
            ..Default::default()
        };
        assert_eq!(
            select_account(&pool, &options(Some("claude-sonnet-5")), 1.0)
                .unwrap()
                .name,
            "alpha"
        );
        assert_ne!(
            select_account(&pool, &options(Some("claude-opus-5")), 1.0)
                .unwrap()
                .name,
            "alpha"
        );
        let order = ["charlie".to_owned()];
        let ordered = AffinityOptions {
            session_id: Some("session-01"),
            account_order: Some(&order),
            ..Default::default()
        };
        assert_eq!(
            select_account(&pool, &ordered, 1.0).unwrap().name,
            "charlie"
        );
        let preferred = AffinityOptions {
            account_order: Some(&order),
            preferred_account: Some("bravo"),
            ..Default::default()
        };
        assert_eq!(
            select_account(&pool, &preferred, 1.0).unwrap().name,
            "bravo"
        );
        let single = vec![pool[0].clone()];
        let error = select_account(&single, &options(Some("claude-opus-5")), 1.0).unwrap_err();
        assert_eq!(error.limited_model.as_deref(), Some("claude-opus-5"));
        assert_eq!(error.soonest_unblock_at, Some(500.0));
        assert!(
            error
                .to_string()
                .contains("usage limit for model claude-opus-5")
        );
    }
    #[test]
    fn key_precedence() {
        assert_eq!(get_affinity_key(&Default::default()), DEFAULT_AFFINITY_KEY);
        assert_eq!(
            get_affinity_key(&AffinityOptions {
                affinity_key: Some("parent"),
                session_id: Some("session"),
                ..Default::default()
            }),
            "parent"
        );
        assert_eq!(
            get_affinity_key(&AffinityOptions {
                session_id: Some("session"),
                ..Default::default()
            }),
            "session"
        );
    }
    #[test]
    fn exact_hrw_winners() {
        let winners: Vec<_> = (1..=6)
            .map(|i| {
                let key = format!("session-{i:02}");
                select_account(
                    &accounts(),
                    &AffinityOptions {
                        session_id: Some(&key),
                        ..Default::default()
                    },
                    0.0,
                )
                .unwrap()
                .name
            })
            .collect();
        assert_eq!(
            winners,
            ["alpha", "alpha", "alpha", "alpha", "bravo", "bravo"]
        );
    }
    #[test]
    fn minimal_disruption() {
        let original = accounts();
        let mut expanded = original.clone();
        let mut delta = original[0].clone();
        delta.name = "delta".into();
        expanded.push(delta);
        let changed: Vec<_> = (1..=6)
            .filter(|i| {
                let key = format!("session-{i:02}");
                let options = AffinityOptions {
                    session_id: Some(&key),
                    ..Default::default()
                };
                select_account(&original, &options, 0.0).unwrap().name
                    != select_account(&expanded, &options, 0.0).unwrap().name
            })
            .collect();
        assert_eq!(changed, [5]);
    }
    #[test]
    fn ancillary_uses_originating_key() {
        let parent = select_account(
            &accounts(),
            &AffinityOptions {
                session_id: Some("parent-session"),
                ..Default::default()
            },
            0.0,
        )
        .unwrap();
        let child = select_account(
            &accounts(),
            &AffinityOptions {
                session_id: Some("isolated-summary"),
                affinity_key: Some("parent-session"),
                ..Default::default()
            },
            0.0,
        )
        .unwrap();
        assert_eq!(parent, child);
    }
    #[test]
    fn pin_and_unblocked_walk() {
        let mut pool = accounts();
        let options = AffinityOptions {
            session_id: Some("session-01"),
            pinned_account: Some("charlie"),
            ..Default::default()
        };
        assert_eq!(
            select_account(&pool, &options, 1000.0).unwrap().name,
            "charlie"
        );
        pool[0].blocked_until = Some(10000.0);
        assert_eq!(
            select_account(
                &pool,
                &AffinityOptions {
                    session_id: Some("session-01"),
                    ..Default::default()
                },
                1000.0
            )
            .unwrap()
            .name,
            "charlie"
        );
    }
    #[test]
    fn single_account_mode_reports_the_pin_source() {
        let mut pool = accounts();
        pool[0].blocked_until = Some(10000.0);
        pool[0].block_reason = Some("rate_limit".into());
        let options = |pinned: Option<&'static str>, source| AffinityOptions {
            pinned_account: pinned,
            pin_source: source,
            account_fallback: Some(false),
            ..Default::default()
        };
        let error = select_account(&pool, &options(Some("alpha"), Some(PinSource::Cli)), 1000.0)
            .unwrap_err();
        assert_eq!(
            error.unavailable_account,
            Some(UnavailableAccount {
                name: "alpha".into(),
                configured: true,
                pinned_by: Some(PinSource::Cli)
            })
        );
        let missing = select_account(
            &pool,
            &options(Some("gone"), Some(PinSource::Settings)),
            1000.0,
        )
        .unwrap_err();
        assert_eq!(
            missing.unavailable_account,
            Some(UnavailableAccount {
                name: "gone".into(),
                configured: false,
                pinned_by: Some(PinSource::Settings)
            })
        );
        let unpinned = select_account(&pool, &options(None, Some(PinSource::Cli)), 1000.0);
        if let Err(error) = unpinned {
            assert!(
                error
                    .unavailable_account
                    .is_some_and(|account| account.pinned_by.is_none())
            );
        }
        assert!(
            select_account(
                &pool,
                &AffinityOptions {
                    pinned_account: Some("alpha"),
                    ..Default::default()
                },
                1000.0
            )
            .is_ok()
        );
    }
    #[test]
    fn expired_typed_auth_block_clears_at_reprobe() {
        let mut pool = accounts();
        for a in &mut pool {
            a.blocked_until = Some(10000.0);
        }
        assert_eq!(
            select_account(&pool, &Default::default(), 1000.0)
                .unwrap_err()
                .soonest_unblock_at,
            Some(10000.0)
        );
        for a in &mut pool {
            a.block_reason = Some("auth_error".into());
        }
        // Upstream affinity.ts clears auth blocks once blockedUntil reaches the re-probe time.
        assert!(select_account(&pool, &Default::default(), 10000.0).is_ok());
    }
    #[test]
    fn auth_blocks_expire_at_the_reprobe_time() {
        let mut pool = accounts();
        pool[0].blocked_until = Some(100.0);
        pool[0].block_reason = Some("auth_error".into());
        assert!(
            select_account(
                &pool,
                &AffinityOptions {
                    pinned_account: Some("alpha"),
                    ..Default::default()
                },
                99.0
            )
            .unwrap()
            .name
                != "alpha"
        );
        assert_eq!(
            select_account(
                &pool,
                &AffinityOptions {
                    pinned_account: Some("alpha"),
                    ..Default::default()
                },
                100.0
            )
            .unwrap()
            .name,
            "alpha"
        );
        let mut legacy_account = pool[0].clone();
        legacy_account.blocked_until = None;
        let legacy = clear_expired_blocks(&[legacy_account], 0.0);
        assert_eq!(legacy[0].block_reason, None);
    }
    #[test]
    fn cache_affine_keeps_the_hrw_winner_and_fill_first_takes_the_first_stored_account() {
        // omo#10146: an absent strategy is cache-affine; fill-first follows the user's order past a blocked account.
        let pool = slots(&["alpha", "beta", "gamma"]);
        let lane = Lane::default();
        for key in ["default-a", "default-b", "default-c"] {
            let winner = rendezvous_order(key, &pool)[0].name.clone();
            let unset = AffinityOptions {
                session_id: Some(key),
                ..Default::default()
            };
            assert_eq!(lane.choose(&pool, &unset), winner);
            assert_eq!(
                lane.choose(&pool, &strategy(AccountStrategy::CacheAffine, key)),
                winner
            );
        }
        let key = (0..20)
            .map(|index| format!("fill-{index}"))
            .find(|key| rendezvous_order(key, &pool)[0].name != "alpha")
            .expect("a key whose HRW winner is not alpha");
        assert_eq!(
            lane.choose(&pool, &strategy(AccountStrategy::FillFirst, &key)),
            "alpha"
        );
        let order = owned(&["gamma", "beta"]);
        let ordered = AffinityOptions {
            account_order: Some(order.as_slice()),
            ..strategy(AccountStrategy::FillFirst, "fill-ordered")
        };
        assert_eq!(lane.choose(&with_blocked(&pool, "gamma"), &ordered), "beta");
    }
    #[test]
    fn round_robin_gives_new_sessions_consecutive_accounts_in_the_stored_order_and_keeps_them() {
        let pool = slots(&["alpha", "beta", "gamma"]);
        let lane = Lane::default();
        let keys = ["rr-new-a", "rr-new-b", "rr-new-c", "rr-new-d"];
        let chosen: Vec<String> = keys
            .iter()
            .map(|key| lane.choose(&pool, &strategy(AccountStrategy::RoundRobin, key)))
            .collect();
        assert_eq!(chosen, ["alpha", "beta", "gamma", "alpha"]);
        for (key, first) in keys.iter().zip(&chosen) {
            assert_eq!(
                &lane.choose(&pool, &strategy(AccountStrategy::RoundRobin, key)),
                first
            );
        }
        let order = owned(&["gamma", "alpha", "beta"]);
        let ordered = Lane::default();
        let chosen: Vec<String> = ["rr-order-a", "rr-order-b", "rr-order-c"]
            .iter()
            .map(|key| {
                let options = AffinityOptions {
                    account_order: Some(order.as_slice()),
                    ..strategy(AccountStrategy::RoundRobin, key)
                };
                ordered.choose(&pool, &options)
            })
            .collect();
        assert_eq!(chosen, ["gamma", "alpha", "beta"]);
    }
    #[test]
    fn a_round_robin_session_keeps_the_replacement_a_block_or_a_headroom_skip_gave_it() {
        let pool = slots(&["alpha", "beta", "gamma"]);
        let lane = Lane::default();
        let blocked = strategy(AccountStrategy::RoundRobin, "rr-block");
        assert_eq!(lane.choose(&pool, &blocked), "alpha");
        assert_eq!(lane.choose(&with_blocked(&pool, "alpha"), &blocked), "beta");
        assert_eq!(lane.choose(&pool, &blocked), "beta");
        let near = strategy(AccountStrategy::RoundRobin, "rr-headroom");
        let first = lane.choose(&pool, &near);
        lane.report(PROVIDER, &first, &[window("quota", 100.0, None)], NOW);
        let replacement = lane.choose(&pool, &near);
        assert_ne!(replacement, first);
        // The original account resets; the session stays on its replacement.
        lane.report(PROVIDER, &first, &[window("quota", 0.0, None)], NOW);
        assert_eq!(lane.choose(&pool, &near), replacement);
    }
    #[test]
    fn a_pin_or_disabled_fallback_takes_no_round_robin_turn_and_a_keyless_request_takes_a_fresh_one()
     {
        // senpi#5100 (c, d).
        let pool = slots(&["alpha", "beta", "gamma"]);
        let lane = Lane::default();
        assert_eq!(
            lane.choose(&pool, &strategy(AccountStrategy::RoundRobin, "rr-pin-a")),
            "alpha"
        );
        let pinned = AffinityOptions {
            pinned_account: Some("gamma"),
            ..strategy(AccountStrategy::RoundRobin, "rr-pin-b")
        };
        assert_eq!(lane.choose(&pool, &pinned), "gamma");
        // With fallback off the request reads the next turn (beta) without taking it.
        let fallback_off = AffinityOptions {
            account_fallback: Some(false),
            ..strategy(AccountStrategy::RoundRobin, "rr-fallback")
        };
        assert_eq!(lane.choose(&pool, &fallback_off), "beta");
        assert_eq!(
            lane.choose(&pool, &strategy(AccountStrategy::RoundRobin, "rr-pin-c")),
            "beta"
        );
        let keyless = AffinityOptions {
            account_strategy: Some(AccountStrategy::RoundRobin),
            ..Default::default()
        };
        let turns: Vec<String> = (0..3).map(|_| lane.choose(&pool, &keyless)).collect();
        assert_eq!(turns, ["gamma", "alpha", "beta"]);
    }
    #[test]
    fn a_pinned_request_on_a_held_session_leaves_the_session_on_its_own_account() {
        let pool = slots(&["alpha", "beta", "gamma"]);
        let lane = Lane::default();
        let session = strategy(AccountStrategy::RoundRobin, "rr-held");
        assert_eq!(lane.choose(&pool, &session), "alpha");
        let pinned = AffinityOptions {
            pinned_account: Some("gamma"),
            ..strategy(AccountStrategy::RoundRobin, "rr-held")
        };
        assert_eq!(lane.choose(&pool, &pinned), "gamma");
        assert_eq!(lane.choose(&pool, &session), "alpha");
    }
    #[test]
    fn a_resident_account_with_fallback_off_serves_or_refuses_under_every_strategy() {
        let pool = slots(&["alpha", "beta", "gamma"]);
        let mut blocked = pool.clone();
        blocked[1].blocked_until = Some(NOW + 60_000.0);
        for account_strategy in STRATEGIES {
            let lane = Lane::default();
            let options = AffinityOptions {
                preferred_account: Some("beta"),
                account_fallback: Some(false),
                ..strategy(account_strategy, "resident")
            };
            assert_eq!(lane.choose(&pool, &options), "beta", "{account_strategy:?}");
            let error = lane
                .select(&blocked, &options)
                .expect_err("the resident account is blocked");
            assert!(
                error
                    .to_string()
                    .starts_with("All Anthropic Subscription accounts are blocked"),
                "{error}"
            );
            assert_eq!(
                error.unavailable_account.map(|account| account.name),
                Some("beta".to_owned())
            );
        }
    }
    #[test]
    fn every_strategy_prefers_headroom_honors_a_pin_and_keeps_serving_when_every_account_is_near() {
        let pool = slots(&["alpha", "beta", "gamma"]);
        let order = owned(&["alpha", "beta", "gamma"]);
        for account_strategy in STRATEGIES {
            let near = Lane::default();
            for account in ["alpha", "beta"] {
                near.report(PROVIDER, account, &[window("quota", 95.0, None)], NOW);
            }
            let options = AffinityOptions {
                account_order: Some(order.as_slice()),
                ..strategy(account_strategy, "headroom")
            };
            assert_eq!(
                near.choose(&pool, &options),
                "gamma",
                "{account_strategy:?}"
            );
            let pinned = AffinityOptions {
                pinned_account: Some("alpha"),
                ..strategy(account_strategy, "pinned")
            };
            assert_eq!(near.choose(&pool, &pinned), "alpha", "{account_strategy:?}");
            let all_near = Lane::default();
            for account in ["alpha", "beta", "gamma"] {
                all_near.report(PROVIDER, account, &[window("quota", 100.0, None)], NOW);
            }
            let unreported = Lane::default().choose(&pool, &strategy(account_strategy, "all-near"));
            assert_eq!(
                all_near.choose(&pool, &strategy(account_strategy, "all-near")),
                unreported,
                "{account_strategy:?}"
            );
        }
    }
    #[test]
    fn a_near_limit_reading_without_a_reset_stops_counting_once_it_is_a_day_old() {
        // senpi#5100 (b).
        let pool = slots(&["alpha", "beta", "gamma"]);
        let order = owned(&["alpha", "beta", "gamma"]);
        let lane = Lane::default();
        let options = AffinityOptions {
            account_order: Some(order.as_slice()),
            ..strategy(AccountStrategy::FillFirst, "reading")
        };
        let near = [window("quota", 99.0, None)];
        lane.report(PROVIDER, "alpha", &near, NOW - 25.0 * HOUR_MS);
        assert_eq!(lane.choose(&pool, &options), "alpha");
        lane.report(PROVIDER, "alpha", &near, NOW - 23.0 * HOUR_MS);
        assert_eq!(lane.choose(&pool, &options), "beta");
    }
    #[test]
    fn a_resident_account_at_95_percent_of_any_live_window_is_skipped() {
        // omo#9234: a preference over the resident account, not a block.
        for used_percent in [95.0, 100.0] {
            let lane = reported(
                PROVIDER,
                &[window("quota", used_percent, Some(NOW + 60_000.0))],
                false,
            );
            assert_eq!(resident_choice(&lane, false), "beta", "{used_percent}");
        }
        let weekly = reported(
            PROVIDER,
            &[window("short", 20.0, None), window("weekly", 95.0, None)],
            false,
        );
        assert_eq!(resident_choice(&weekly, false), "beta");
    }
    #[test]
    fn headroom_never_moves_a_resident_account_without_live_evidence_or_past_a_pin() {
        for (lane, why) in [
            (
                reported(PROVIDER, &[window("quota", 94.99, None)], false),
                "below the threshold",
            ),
            (
                reported(PROVIDER, &[window("quota", 100.0, Some(NOW))], false),
                "a window whose reset passed",
            ),
            (
                reported(PROVIDER, &[window("quota", 99.0, None)], true),
                "every account near its limit",
            ),
            (reported(PROVIDER, &[], false), "no reported usage"),
            (
                reported("other-provider", &[window("quota", 100.0, None)], false),
                "another provider's limits",
            ),
            (
                reported(
                    PROVIDER,
                    &[
                        window("short", 100.0, Some(NOW - 1.0)),
                        window("weekly", 20.0, None),
                    ],
                    false,
                ),
                "an expired window beside a healthy one",
            ),
        ] {
            assert_eq!(resident_choice(&lane, false), "alpha", "{why}");
        }
        let near = reported(PROVIDER, &[window("quota", 100.0, None)], false);
        assert_eq!(resident_choice(&near, true), "alpha");
    }
    #[test]
    fn a_near_resident_is_kept_over_a_blocked_or_fallback_off_pool_and_a_replacement_stays() {
        let pool = slots(&["alpha", "beta"]);
        let order = owned(&["alpha", "beta"]);
        let replacement = AffinityOptions {
            account_order: Some(order.as_slice()),
            preferred_account: Some("beta"),
            ..Default::default()
        };
        let reset = reported(PROVIDER, &[window("quota", 0.0, None)], false);
        assert_eq!(reset.choose(&pool, &replacement), "beta");
        let near = reported(PROVIDER, &[window("quota", 95.0, None)], false);
        let resident = AffinityOptions {
            account_order: Some(order.as_slice()),
            preferred_account: Some("alpha"),
            ..Default::default()
        };
        assert_eq!(
            near.choose(&with_blocked(&pool, "beta"), &resident),
            "alpha"
        );
        let fallback_off = AffinityOptions {
            account_order: Some(order.as_slice()),
            account_fallback: Some(false),
            ..Default::default()
        };
        assert_eq!(near.choose(&pool, &fallback_off), "alpha");
    }
}
