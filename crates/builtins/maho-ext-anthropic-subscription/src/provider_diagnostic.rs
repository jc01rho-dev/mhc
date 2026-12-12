//! The provider diagnostic of a refused Anthropic Subscription account pool (senpi `provider-diagnostic.ts`,
//! senpi#4672 and senpi#3975).
//!
//! Only the pool-refusal half of senpi's `anthropicSubscriptionDiagnostic` exists here: the diagnostic of a classified
//! SDK failure (auth, rate limit, overloaded, billing, organization, thinking-binding mismatch) is not ported.
use crate::affinity::AllAccountsBlockedError;
use maho_ai::types::{
    ProviderDiagnostic, ProviderDiagnosticCategory as Category,
    ProviderDiagnosticEvidence as Evidence, sanitize_provider_diagnostic,
};

fn structured_with_pool(
    category: Category,
    code: &str,
    resets_at: Option<i64>,
    accounts: Option<&[crate::affinity::BlockedAccountState]>,
    pool_resets_at: Option<i64>,
) -> Option<ProviderDiagnostic> {
    // senpi#8286: the pool detail names every account. A failed login, billing or organization block is stored with a
    // re-probe deadline but lasts until someone acts, so it is listed with no deadline.
    let account_pool = accounts.and_then(|accounts| {
        maho_ai::provider_diagnostic_account_pool::account_pool_detail(
            accounts
                .iter()
                .map(|account| {
                    maho_ai::provider_diagnostic_account_pool::AccountPoolBlockedAccount {
                        name: account.name.clone(),
                        reason: account.reason.clone(),
                        blocked_until: if crate::affinity::is_user_action_block(&account.reason) {
                            None
                        } else {
                            account.until.map(|until| until as i64)
                        },
                    }
                })
                .collect(),
            pool_resets_at,
        )
    });
    sanitize_provider_diagnostic(&ProviderDiagnostic {
        category,
        http_status: None,
        code: Some(code.to_owned()),
        evidence: Evidence::StructuredCode,
        resets_at,
        account_pool,
    })
}

/// A pool the extension refused locally is `auth` when every account waits on a new login, and `rate_limit` with the
/// soonest reset only when every account that can come back on its own is rate-limited (senpi#3975). A pool held by
/// billing, organization, or unknown blocks, and a pin to an account that is no longer configured, get no
/// diagnostic, so a goal never parks on them. The refusal is found as the error itself or as a cause it carries, so
/// wrapping never hides it; the result is revalidated against the closed vocabulary.
pub fn pool_refusal_diagnostic(error: &anyhow::Error) -> Option<ProviderDiagnostic> {
    let pool = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<AllAccountsBlockedError>())?;
    if pool
        .unavailable_account
        .as_ref()
        .is_some_and(|account| !account.configured)
    {
        return None;
    }
    // A refusal with account fallback off speaks for its one account, not the pool: it keeps that account's own
    // guidance and carries no pool detail (senpi#8286 review).
    let accounts = pool
        .unavailable_account
        .is_none()
        .then_some(&pool.accounts[..]);
    if pool.block_reason == Some("auth_error") {
        return structured_with_pool(
            Category::Auth,
            "account_pool_auth_blocked",
            None,
            accounts,
            None,
        );
    }
    if pool.rate_limited_until.is_none() {
        // senpi#8286: nothing brings this pool back on its own; name the accounts and the one to
        // unblock under `unknown`, never a limit, so a goal still does not park on it.
        if pool.accounts.is_empty() {
            return None;
        }
        return structured_with_pool(
            Category::Unknown,
            "account_pool_unavailable",
            None,
            accounts,
            None,
        );
    }
    let resets_at = pool.rate_limited_until.map(|until| until as i64);
    structured_with_pool(
        Category::RateLimit,
        "account_pool_blocked",
        resets_at,
        accounts,
        resets_at,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::affinity::UnavailableAccount;

    const SOONEST: f64 = 1_795_359_840_000.0;

    fn refusal(
        block_reason: Option<&'static str>,
        rate_limited_until: Option<f64>,
    ) -> AllAccountsBlockedError {
        AllAccountsBlockedError {
            soonest_unblock_at: Some(SOONEST),
            block_reason,
            unavailable_account: None,
            limited_model: None,
            rate_limited_until,
            accounts: Box::default(),
        }
    }

    /// 2026-12-08T10:00:00Z, the clock senpi's 8286 regression pins.
    const NOW: f64 = 1_796_724_000_000.0;
    /// A billing block's re-probe time: a deadline, never a reset.
    const BILLING_PROBE: f64 = 1_796_724_300_000.0;
    /// A failed login is stored with a far deadline; it still lasts until a new login.
    const LOGIN_HOLD: f64 = 1_796_896_800_000.0;

    fn blocked(name: &str, reason: &str, until: f64) -> crate::accounts::AccountSlot {
        crate::accounts::AccountSlot {
            name: name.into(),
            blocked_until: Some(until),
            block_reason: Some(reason.into()),
            ..Default::default()
        }
    }

    fn refusal_of(accounts: &[crate::accounts::AccountSlot]) -> anyhow::Error {
        anyhow::Error::new(
            crate::affinity::select_account(
                accounts,
                &crate::affinity::AffinityOptions::default(),
                NOW,
            )
            .expect_err("every account is blocked"),
        )
    }

    #[test]
    fn a_pool_of_failed_logins_asks_to_sign_in_again_naming_every_account() {
        // Gate M4 (senpi#8286 "asks for a new login"): select_account -> diagnostic -> sanitize.
        let diagnostic = pool_refusal_diagnostic(&refusal_of(&[
            blocked("work", "auth_error", LOGIN_HOLD),
            blocked("home", "auth_error", LOGIN_HOLD),
        ]))
        .expect("auth diagnostic");
        assert_eq!(diagnostic.category, Category::Auth);
        assert_eq!(
            diagnostic.code.as_deref(),
            Some("account_pool_auth_blocked")
        );
        let pool = diagnostic.account_pool.expect("pool detail");
        // A failed login's stored deadline is not when it comes back, so it is listed without one.
        assert_eq!(
            pool.accounts
                .iter()
                .map(|a| (a.name.as_str(), a.reason.as_str(), a.blocked_until))
                .collect::<Vec<_>>(),
            vec![("work", "auth_error", None), ("home", "auth_error", None)]
        );
        assert_eq!(
            pool.next_step,
            maho_ai::provider_diagnostic_account_pool::AccountPoolNextStep::Relogin {
                accounts: vec!["work".into(), "home".into()]
            }
        );
    }

    #[test]
    fn a_pool_nothing_brings_back_names_the_account_to_unblock_without_parking() {
        // Gate M4 (senpi#8286 "names the account to unblock"): billing + failed login, no rate limit.
        let diagnostic = pool_refusal_diagnostic(&refusal_of(&[
            blocked("work", "billing", BILLING_PROBE),
            blocked("home", "auth_error", LOGIN_HOLD),
        ]))
        .expect("unavailable diagnostic");
        assert_eq!(diagnostic.category, Category::Unknown);
        assert_eq!(diagnostic.code.as_deref(), Some("account_pool_unavailable"));
        assert_eq!(diagnostic.resets_at, None);
        let pool = diagnostic.account_pool.expect("pool detail");
        // A billing block's stored deadline is a re-probe time, not when the account is back (senpi#8286 review).
        assert_eq!(
            pool.accounts
                .iter()
                .map(|a| (a.name.as_str(), a.reason.as_str(), a.blocked_until))
                .collect::<Vec<_>>(),
            vec![("work", "billing", None), ("home", "auth_error", None)]
        );
        assert_eq!(
            pool.next_step,
            maho_ai::provider_diagnostic_account_pool::AccountPoolNextStep::Unblock {
                account: "work".into()
            }
        );
    }

    /// 2026-12-08T13:00:00Z: when a rate-limited account of senpi's 8286 fixtures is back.
    const LIMITED_UNTIL: f64 = 1_796_734_800_000.0;

    fn listed(
        pool: &maho_ai::provider_diagnostic_account_pool::AccountPoolDiagnostic,
    ) -> Vec<(&str, &str, Option<i64>)> {
        pool.accounts
            .iter()
            .map(|a| (a.name.as_str(), a.reason.as_str(), a.blocked_until))
            .collect()
    }

    #[test]
    fn billing_and_organization_re_probe_times_stay_out_of_the_accounts_availability() {
        // senpi#8286 review: a billing or organization block lasts until someone acts.
        let manual = pool_refusal_diagnostic(&refusal_of(&[
            blocked("work", "billing", BILLING_PROBE),
            blocked("team", "org_not_allowed", BILLING_PROBE),
        ]))
        .expect("unavailable diagnostic");
        assert_eq!(
            listed(&manual.account_pool.expect("pool detail")),
            vec![("work", "billing", None), ("team", "org_not_allowed", None)]
        );
        let mixed = pool_refusal_diagnostic(&refusal_of(&[
            blocked("work", "rate_limit", LIMITED_UNTIL),
            blocked("home", "billing", BILLING_PROBE),
        ]))
        .expect("rate limit diagnostic");
        assert_eq!(mixed.code.as_deref(), Some("account_pool_blocked"));
        assert_eq!(mixed.resets_at, Some(LIMITED_UNTIL as i64));
        let pool = mixed.account_pool.expect("pool detail");
        assert_eq!(
            listed(&pool),
            vec![
                ("work", "rate_limit", Some(LIMITED_UNTIL as i64)),
                ("home", "billing", None)
            ]
        );
        assert_eq!(
            pool.next_step,
            maho_ai::provider_diagnostic_account_pool::AccountPoolNextStep::Wait {
                resets_at: LIMITED_UNTIL as i64
            }
        );
    }

    #[test]
    fn a_pool_larger_than_the_detail_bound_keeps_its_flat_diagnostic() {
        let accounts: Vec<_> = (0..17)
            .map(|index| blocked(&format!("acct-{index}"), "rate_limit", LIMITED_UNTIL))
            .collect();
        assert_eq!(
            pool_refusal_diagnostic(&refusal_of(&accounts)),
            Some(ProviderDiagnostic {
                category: Category::RateLimit,
                http_status: None,
                code: Some("account_pool_blocked".to_owned()),
                evidence: Evidence::StructuredCode,
                resets_at: Some(LIMITED_UNTIL as i64),
                account_pool: None,
            })
        );
    }

    #[test]
    fn a_blocked_pin_with_account_fallback_off_keeps_its_single_account_guidance() {
        // senpi#8286 review: the refusal speaks for the pinned account, not for the healthy account beside it.
        let healthy = crate::accounts::AccountSlot {
            name: "home".into(),
            ..Default::default()
        };
        let refused = crate::affinity::select_account(
            &[blocked("work", "rate_limit", LIMITED_UNTIL), healthy],
            &crate::affinity::AffinityOptions {
                pinned_account: Some("work"),
                account_fallback: Some(false),
                ..Default::default()
            },
            NOW,
        )
        .expect_err("the pinned account is blocked");
        assert_eq!(
            pool_refusal_diagnostic(&anyhow::Error::new(refused)),
            Some(ProviderDiagnostic {
                category: Category::RateLimit,
                http_status: None,
                code: Some("account_pool_blocked".to_owned()),
                evidence: Evidence::StructuredCode,
                resets_at: Some(LIMITED_UNTIL as i64),
                account_pool: None,
            })
        );
    }

    #[test]
    fn a_pool_waiting_only_on_rate_limits_is_a_rate_limit_with_the_soonest_reset() {
        let diagnostic = pool_refusal_diagnostic(&anyhow::Error::new(refusal(None, Some(SOONEST))))
            .expect("diagnostic");
        assert_eq!(diagnostic.category, Category::RateLimit);
        assert_eq!(diagnostic.code.as_deref(), Some("account_pool_blocked"));
        assert_eq!(diagnostic.resets_at, Some(SOONEST as i64));
    }

    #[test]
    fn a_pool_where_every_account_needs_a_new_login_is_auth_without_a_reset() {
        let diagnostic =
            pool_refusal_diagnostic(&anyhow::Error::new(refusal(Some("auth_error"), None)))
                .expect("diagnostic");
        assert_eq!(diagnostic.category, Category::Auth);
        assert_eq!(
            diagnostic.code.as_deref(),
            Some("account_pool_auth_blocked")
        );
        assert_eq!(diagnostic.resets_at, None);
    }

    #[test]
    fn a_pool_held_by_billing_or_an_unknown_block_gets_no_diagnostic_so_a_goal_never_parks_on_it() {
        assert!(pool_refusal_diagnostic(&anyhow::Error::new(refusal(None, None))).is_none());
        assert!(
            pool_refusal_diagnostic(&anyhow::Error::new(refusal(Some("rate_limit"), None)))
                .is_none()
        );
    }

    #[test]
    fn a_pin_to_an_account_that_is_no_longer_configured_is_a_configuration_error_not_a_limit() {
        let mut pool = refusal(None, Some(SOONEST));
        pool.unavailable_account = Some(UnavailableAccount {
            name: "gone".into(),
            configured: false,
            pinned_by: None,
        });
        assert!(pool_refusal_diagnostic(&anyhow::Error::new(pool)).is_none());
    }

    #[test]
    fn the_refusal_is_found_as_the_cause_of_a_wrapping_failure() {
        let wrapped =
            anyhow::Error::new(refusal(None, Some(SOONEST))).context("while preparing the turn");
        let diagnostic = pool_refusal_diagnostic(&wrapped).expect("diagnostic");
        assert_eq!(diagnostic.code.as_deref(), Some("account_pool_blocked"));
        assert!(pool_refusal_diagnostic(&anyhow::anyhow!("connection reset")).is_none());
    }
}
