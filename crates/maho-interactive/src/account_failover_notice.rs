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
            assert!(!notice.ends_with(": it failed."), "{notice}");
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
}
