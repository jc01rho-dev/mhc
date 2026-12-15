use crate::{
    affinity::AllAccountsBlockedError,
    errors::{SdkErrorKind, classify_sdk_error},
};

pub fn with_auth_guidance(error: &anyhow::Error) -> String {
    with_account_auth_guidance(error, None)
}

pub fn with_account_auth_guidance(
    error: &anyhow::Error,
    account: Option<&crate::account_context::AccountContext>,
) -> String {
    with_account_auth_guidance_at(error, account, maho_ai::utils::diagnostics::now_ms() as f64)
}

fn model_limit_sentence(blocked: &AllAccountsBlockedError, model: &str, now: f64) -> String {
    let lead = match &blocked.unavailable_account {
        None => format!(
            "{}{model}",
            maho_core::retry_fallback::classification_text::CLAUDE_POOL_MODEL_LIMIT_LEAD
        ),
        Some(account) => format!(
            "Claude account '{}' has hit the usage limit for model {model}",
            account.name
        ),
    };
    let Some(until) = blocked.soonest_unblock_at.filter(|until| until.is_finite()) else {
        return format!("{lead}.");
    };
    let wait_ms = (until - now).max(0.0);
    let minutes = (wait_ms / 60_000.0).ceil() as u64;
    format!(
        "{lead}; it resets in {} hours {} minutes, at {}.",
        minutes / 60,
        minutes % 60,
        crate::model_blocks::iso_ms(until)
    )
}

fn pool_block_reason(blocked: &AllAccountsBlockedError) -> &'static str {
    match blocked.block_reason {
        Some("auth_error") => "authentication error",
        Some("rate_limit") => "rate limit",
        Some("billing") => "billing error",
        Some("org_not_allowed") => "organization restriction",
        Some(other) => other,
        None => "blocked accounts",
    }
}

fn retry_after_marker(blocked: &AllAccountsBlockedError, now: f64) -> String {
    match blocked.soonest_unblock_at.filter(|until| until.is_finite()) {
        Some(until) if blocked.block_reason != Some("auth_error") => {
            format!(
                " (retry-after-ms: {})",
                (until - now).max(0.0).ceil() as u64
            )
        }
        _ => String::new(),
    }
}

/// senpi `withAuthGuidance` with the attempt's account context (`errorAccountContext`): a billing error or "out of
/// extra usage" names the account the turn ran on and how to move off it.
pub fn with_account_auth_guidance_at(
    error: &anyhow::Error,
    account: Option<&crate::account_context::AccountContext>,
    now: f64,
) -> String {
    let message = error.to_string();
    if let Some(blocked) = error.downcast_ref::<AllAccountsBlockedError>() {
        let guidance = if let Some(account) = &blocked.unavailable_account {
            crate::guidance::single_account_unavailable_guidance(
                account,
                blocked.soonest_unblock_at,
                blocked.block_reason,
            )
        } else {
            // senpi#4712: every pool-blocked rendering opens with `CLAUDE_POOL_BLOCKED_HEADING` so
            // `fallback_classification_text` strips per-account names below it before classifying.
            let mut lines = vec![format!(
                "{}{}).",
                maho_core::retry_fallback::classification_text::CLAUDE_POOL_BLOCKED_HEADING,
                pool_block_reason(blocked)
            )];
            if blocked.block_reason != Some("auth_error") {
                // The pool's own sentence keeps the reset instant a reader (and the goal's legacy
                // ISO-instant fallback) relies on; it sits below the heading, so no classifier reads it.
                lines.push(message.clone());
            }
            for account in blocked.accounts.iter() {
                lines.push(format!("  account '{}': {}", account.name, account.reason));
            }
            if blocked.block_reason == Some("auth_error") {
                lines.push(
                    "  /login anthropic-subscription - re-authenticate to refresh the blocked account"
                        .to_owned(),
                );
                lines.push("  /claude-account list - inspect account states".to_owned());
            } else {
                lines.push("  /claude-account list - inspect account states".to_owned());
                lines.push("  /login anthropic-subscription - add another account".to_owned());
            }
            lines.join("\n")
        };
        let marker = retry_after_marker(blocked, now);
        return match &blocked.limited_model {
            Some(model) => format!(
                "{}\n{guidance}{marker}",
                model_limit_sentence(blocked, model, now)
            ),
            None => format!("{guidance}{marker}"),
        };
    }
    let kind = classify_sdk_error(&serde_json::Value::String(message.clone())).kind;
    if let Some(account) = account
        && (kind == SdkErrorKind::Billing || out_of_extra_usage(&message))
    {
        let selected = format!(
            "Claude account '{}' (source: {}).",
            account.account_label,
            account.account_source.as_str()
        );
        let action =
            if account.account_source == crate::account_context::AccountContextSource::Ambient {
                "Switch the Claude Code login, or top up at claude.ai/settings/usage.".to_owned()
            } else {
                format!(
                    "{} Or top up this account at claude.ai/settings/usage.",
                    crate::guidance::switch_account_line(account.pin_source).trim()
                )
            };
        return format!("{message}\n{selected} {action}");
    }
    let hint = match kind {
        SdkErrorKind::OrgNotAllowed => Some(
            "This organization's policy disallows subscription OAuth use here. Use an API key (ANTHROPIC_API_KEY) or an account from an allowed organization.",
        ),
        SdkErrorKind::Billing => Some(
            "The selected Claude account has a billing problem. Check the plan at claude.com or switch accounts with /claude-account pin <name>.",
        ),
        SdkErrorKind::LoginUnreadable => Some(
            "Claude Code could not read this account's login. If your Mac's keychain is locked, unlock it (security unlock-keychain) and retry; otherwise run /login anthropic-subscription.",
        ),
        SdkErrorKind::AuthError => Some(
            "The account's OAuth token was rejected. Re-run /login anthropic-subscription to refresh it, or remove the account with /claude-account remove <name>.",
        ),
        SdkErrorKind::Entitlement => Some(
            "This model needs usage credits on the selected Claude account (it is not included in the subscription). Switch models with /model, enable usage credits at claude.com, or pick another account with /claude-account pin <name>.",
        ),
        _ => None,
    };
    match hint {
        Some(hint) => format!("{message}\n{hint}"),
        None => message,
    }
}

/// `/\bout of extra usage\b/i`.
fn out_of_extra_usage(message: &str) -> bool {
    static PATTERN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\bout of extra usage\b").expect("extra usage pattern")
    });
    PATTERN.is_match(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account_context::{AccountContext, AccountContextSource};
    use crate::affinity::PinSource;

    fn account(source: AccountContextSource, pin_source: Option<PinSource>) -> AccountContext {
        AccountContext {
            account_label: "work".into(),
            account_source: source,
            pin_source,
        }
    }

    #[test]
    fn billing_guidance_names_the_attempted_account_and_its_action() {
        let error =
            anyhow::Error::msg("You're out of extra usage. Add more at claude.ai/settings/usage");
        let text = with_account_auth_guidance(
            &error,
            Some(&account(AccountContextSource::Login, Some(PinSource::Cli))),
        );
        assert!(
            text.contains("Claude account 'work' (source: login)."),
            "{text}"
        );
        assert!(text.contains("start a new session with another --claude-account to switch. Or top up this account at claude.ai/settings/usage."), "{text}");
        let ambient =
            with_account_auth_guidance(&error, Some(&account(AccountContextSource::Ambient, None)));
        assert!(ambient.ends_with("Claude account 'work' (source: ambient). Switch the Claude Code login, or top up at claude.ai/settings/usage."), "{ambient}");
        let stored =
            with_account_auth_guidance(&error, Some(&account(AccountContextSource::Import, None)));
        assert!(
            stored.contains(
                "/claude-account pin <name>  - switch to another account Or top up this account"
            ),
            "{stored}"
        );
    }

    #[test]
    fn without_an_account_or_a_billing_error_the_generic_guidance_stays() {
        let error = anyhow::Error::msg("You're out of extra usage.");
        assert_eq!(
            with_account_auth_guidance(&error, None),
            "You're out of extra usage."
        );
        let other = anyhow::Error::msg("connection reset");
        assert_eq!(
            with_account_auth_guidance(&other, Some(&account(AccountContextSource::Login, None))),
            "connection reset"
        );
    }

    #[test]
    fn model_scoped_pool_block_emits_model_limit_sentence_and_retry_after_marker() {
        let blocked = AllAccountsBlockedError {
            soonest_unblock_at: Some(3_900_000.0),
            block_reason: Some("rate_limit"),
            unavailable_account: None,
            limited_model: Some("claude-opus-5".into()),
            rate_limited_until: None,
            accounts: Box::default(),
        };
        let text = with_account_auth_guidance_at(&anyhow::Error::new(blocked), None, 0.0);
        assert!(
            text.starts_with(
                "All Anthropic Subscription accounts have hit the usage limit for model claude-opus-5; it resets in 1 hours 5 minutes, at 1970-01-01T01:05:00.000Z.\n"
            ),
            "{text}"
        );
        assert!(text.ends_with(" (retry-after-ms: 3900000)"), "{text}");
    }

    /// senpi#4712 (row 119): real output from `with_account_auth_guidance_at` carrying misleading
    /// account names (`billing-team`, `Opus weekly limit`) keeps its fixed heading and retry marker
    /// through `fallback_classification_text`, and never fools the billing or quota classifiers.
    #[test]
    fn real_pool_guidance_with_misleading_account_names_does_not_misclassify() {
        use crate::affinity::BlockedAccountState;
        use maho_core::retry_fallback::{
            billing::is_billing_error_message, circuit_probes::is_quota_exhaustion_message,
            classification_text::fallback_classification_text,
        };

        let auth_blocked = AllAccountsBlockedError {
            soonest_unblock_at: None,
            block_reason: Some("auth_error"),
            unavailable_account: None,
            limited_model: None,
            rate_limited_until: None,
            accounts: Box::from([
                BlockedAccountState {
                    name: "billing-team".into(),
                    reason: "auth_error".into(),
                    until: None,
                },
                BlockedAccountState {
                    name: "Opus weekly limit".into(),
                    reason: "auth_error".into(),
                    until: None,
                },
            ]),
        };
        let rendered = with_account_auth_guidance_at(&anyhow::Error::new(auth_blocked), None, 0.0);
        assert!(rendered.contains("billing-team"), "{rendered}");
        assert!(rendered.contains("Opus weekly limit"), "{rendered}");
        let classified = fallback_classification_text(Some(&rendered)).expect("classified");
        assert!(!classified.contains("billing-team"), "{classified}");
        assert!(!classified.contains("Opus weekly limit"), "{classified}");
        assert!(!is_billing_error_message(Some(&rendered)), "{rendered}");
        assert!(!is_quota_exhaustion_message(Some(&rendered)), "{rendered}");

        let model_blocked = AllAccountsBlockedError {
            soonest_unblock_at: Some(60_000.0),
            block_reason: Some("rate_limit"),
            unavailable_account: None,
            limited_model: Some("claude-opus-5".into()),
            rate_limited_until: Some(60_000.0),
            accounts: Box::from([BlockedAccountState {
                name: "billing-team".into(),
                reason: "rate_limit".into(),
                until: Some(60_000.0),
            }]),
        };
        let rendered_limit =
            with_account_auth_guidance_at(&anyhow::Error::new(model_blocked), None, 0.0);
        assert!(rendered_limit.contains("billing-team"), "{rendered_limit}");
        let classified_limit =
            fallback_classification_text(Some(&rendered_limit)).expect("classified");
        assert!(
            !classified_limit.contains("billing-team"),
            "{classified_limit}"
        );
        assert!(
            classified_limit.starts_with(
                maho_core::retry_fallback::classification_text::CLAUDE_POOL_MODEL_LIMIT_LEAD
            ),
            "{classified_limit}"
        );
        assert_eq!(
            maho_ai::utils::retry_hint::parse_retry_after_ms_marker(classified_limit.as_ref()),
            Some(60_000)
        );
        assert!(
            !is_billing_error_message(Some(&rendered_limit)),
            "{rendered_limit}"
        );
    }
}
