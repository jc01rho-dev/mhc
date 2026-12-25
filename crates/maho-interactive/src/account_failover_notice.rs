//! Port of senpi `modes/interactive/account-failover-notice.ts`.

/// Every kind is named, so a switch never reads as a bare "it failed" (senpi#8570); session.log has the error itself.
fn account_failover_reason(reason: &str) -> &'static str {
    match reason {
        "auth_error" => "its login expired or was refused",
        "login_unreadable" => "this process could not read its login",
        "rate_limit" => "it hit a rate or usage limit",
        "billing" => "its account is out of credit",
        "overloaded" => "it was overloaded",
        "org_not_allowed" => "its organization is not allowed",
        "entitlement" => "it is not entitled to this model",
        "context_overflow" => "the request was too long for it",
        "long_context_unavailable" => "it has no long-context window",
        _ => "the request failed (see session.log)",
    }
}

pub fn format_account_failover_notice(
    provider: &str,
    from: &str,
    to: &str,
    reason: &str,
    background: bool,
) -> String {
    let switched = if background {
        "A background request switched"
    } else {
        "Switched"
    };
    format!(
        "{switched} {provider} account {from} -> {to}: {}.",
        account_failover_reason(reason)
    )
}

/// senpi `formatSignInEndingNotice`: `ends_at` is epoch milliseconds, shown in UTC to the minute.
pub fn format_sign_in_ending_notice(provider: &str, account: &str, ends_at: u64) -> String {
    let when = i64::try_from(ends_at)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|at| at.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "an unknown time".to_owned());
    format!(
        "The {provider} sign-in for account {account} ends at {when} UTC. Run /login {provider} before then."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_is_named_instead_of_a_bare_it_failed() {
        for reason in [
            "rate_limit",
            "overloaded",
            "auth_error",
            "login_unreadable",
            "billing",
            "org_not_allowed",
            "entitlement",
            "context_overflow",
            "long_context_unavailable",
            "other",
        ] {
            let notice = format_account_failover_notice("p", "a", "b", reason, false);
            assert_eq!(
                notice,
                format!(
                    "Switched p account a -> b: {}.",
                    account_failover_reason(reason)
                )
            );
            assert!(!notice.ends_with(": it failed."));
            assert_ne!(account_failover_reason(reason), "it failed");
        }
    }

    #[test]
    fn a_switch_on_a_request_without_a_session_says_it_came_from_a_background_request() {
        assert_eq!(
            format_account_failover_notice(
                "anthropic-subscription",
                "default",
                "team",
                "login_unreadable",
                true
            ),
            "A background request switched anthropic-subscription account default -> team: this process could not read its login."
        );
    }

    #[test]
    fn the_sign_in_ending_notice_names_the_account_and_the_utc_minute() {
        let notice = format_sign_in_ending_notice("p", "work", 1_797_638_400_000);
        assert!(notice.contains("account work"));
        assert!(notice.contains("2026-12-19 00:00 UTC"));
        assert!(notice.contains("/login p"));
    }
}
