use regex::Regex;
use std::sync::OnceLock;

pub fn is_billing_error_message(message: Option<&str>) -> bool {
    // senpi#4712: a pool refusal's account names are display-only, so they are never classified.
    let message = super::classification_text::fallback_classification_text(message);
    let Some(message) = message else {
        return false;
    };
    static STRONG_PATTERN: OnceLock<Result<Regex, regex::Error>> = OnceLock::new();
    if STRONG_PATTERN
        .get_or_init(|| {
            Regex::new(r"(?i)credit[- ]balance|insufficient[_ -]quota|purchase credits|credits[-_ ]required|credits are required|enforced_spend_limit_reached|reached your specified (?:workspace )?API usage limits|reached your API usage limits|usage_limit_reached|usage_not_included|usage limit has been reached")
        })
        .as_ref()
        .is_ok_and(|pattern| pattern.is_match(&message))
    {
        return true;
    }
    static BILLING_PATTERN: OnceLock<Result<Regex, regex::Error>> = OnceLock::new();
    if !BILLING_PATTERN
        .get_or_init(|| Regex::new(r"(?i)\bbilling\b"))
        .as_ref()
        .is_ok_and(|pattern| pattern.is_match(&message))
    {
        return false;
    }
    // senpi#4632: bare "Billing" prose on a transient 5xx is a gateway dependency failure, not a
    // spent account — it must not pin the fallback or hold the whole provider as an account limit.
    static TRANSIENT_SERVER_SIGNAL_PATTERN: OnceLock<Result<Regex, regex::Error>> = OnceLock::new();
    !TRANSIENT_SERVER_SIGNAL_PATTERN
        .get_or_init(|| {
            Regex::new(r#"(?i)(?:^|[^0-9])(?:500|502|503|504|520|522|524)(?:[^0-9]|$)|"type"\s*:\s*"server_error""#)
        })
        .as_ref()
        .is_ok_and(|pattern| pattern.is_match(&message))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quota_and_credits_are_billing_but_rate_limits_are_not() {
        for message in [
            "credit balance exhausted",
            "insufficient_quota",
            "BILLING limit",
            "purchase credits",
            "credits_required",
            "credits are required",
            "enforced_spend_limit_reached",
            "You have reached your specified workspace API usage limits",
            "You have reached your API usage limits",
            "usage_limit_reached",
            "usage_not_included",
            "usage limit has been reached",
        ] {
            assert!(is_billing_error_message(Some(message)));
        }
        for message in ["rate limit", "HTTP 429", "rebillingx"] {
            assert!(!is_billing_error_message(Some(message)));
        }
        assert!(!is_billing_error_message(None));
    }

    /// senpi#4632: a 503 whose body says "Billing Scope" (a billing-lookup timeout, not a spent
    /// account) must not become a billing failure or an account-wide usage limit.
    #[test]
    fn a_billing_scope_503_is_not_a_billing_failure() {
        let billing_scope_503 = r#"opendesign API error (503): {"error":{"type":"server_error","code":"workspace_billing_scope_unavailable","message":"[code=workspace_billing_scope_unavailable] resolve Billing Scope: Get "https://amr-api.open-design.ai/api/internal/billing/scope/x": dial tcp: i/o timeout"}}"#;
        assert!(!is_billing_error_message(Some(billing_scope_503)));
        assert!(
            crate::retry_fallback::usage_limit::usage_limit_scope_text(Some(billing_scope_503))
                .is_none()
        );
    }

    #[test]
    fn genuine_quota_refusals_stay_billing_classed_with_account_scope() {
        let quota_429 = r#"openai API error (429): {"error":{"code":"insufficient_quota","message":"You exceeded your current quota"}}"#;
        assert!(is_billing_error_message(Some(quota_429)));
        assert_eq!(
            crate::retry_fallback::usage_limit::usage_limit_scope_text(Some(quota_429)),
            Some(maho_ai::types::UsageLimitScope::Account)
        );
        let quota_503 = r#"gateway API error (503): {"error":{"type":"server_error","code":"insufficient_quota","message":"insufficient_quota: you exceeded your current quota"}}"#;
        assert!(is_billing_error_message(Some(quota_503)));
        assert_eq!(
            crate::retry_fallback::usage_limit::usage_limit_scope_text(Some(quota_503)),
            Some(maho_ai::types::UsageLimitScope::Account)
        );
    }

    /// senpi#3637: Anthropic's spend-limit refusals are billing failures with account scope.
    #[test]
    fn anthropic_spend_limit_refusals_are_billing_with_account_scope() {
        for message in [
            r#"400 {"type":"error","error":{"type":"invalid_request_error","message":"You have reached your specified API usage limits. You will regain access on 2026-11-01 at 00:00 UTC."}}"#,
            r#"400 {"type":"error","error":{"type":"invalid_request_error","message":"You have reached your specified workspace API usage limits. You will regain access on 2026-11-01 at 00:00 UTC."}}"#,
            r#"429 {"type":"error","error":{"type":"rate_limit_error","message":"You have reached your API usage limits: your organization has crossed its monthly API usage threshold.","details":{"error_code":"enforced_spend_limit_reached"}}}"#,
            r#"503 {"type":"error","error":{"type":"rate_limit_error","message":"You have reached your API usage limits: your organization has crossed its monthly API usage threshold.","details":{"error_code":"enforced_spend_limit_reached"}}}"#,
        ] {
            assert!(is_billing_error_message(Some(message)), "{message}");
            assert_eq!(
                crate::retry_fallback::usage_limit::usage_limit_scope_text(Some(message)),
                Some(maho_ai::types::UsageLimitScope::Account),
                "{message}"
            );
        }
        assert!(!is_billing_error_message(Some(
            r#"429 {"type":"error","error":{"type":"rate_limit_error","message":"Number of request tokens has exceeded your per-minute rate limit."}}"#
        )));
    }

    /// senpi#4712: a pool refusal's account labels are display-only, so an account called `billing-team`
    /// cannot turn an authentication refusal into a billing fallback.
    #[test]
    fn a_pool_refusal_named_billing_stays_an_authentication_failure() {
        let refusal = "All Claude accounts for anthropic-subscription are currently blocked (authentication error).\n  account 'billing-team': auth_error\n  /login anthropic-subscription - re-authenticate\n  /claude-account list - inspect account states";
        assert!(!is_billing_error_message(Some(refusal)));
        // The heading itself is still read: a refusal whose fixed heading names billing classifies.
        let billing = "All Claude accounts for anthropic-subscription are currently blocked (billing error).\n  account 'billing-team': billing";
        assert!(is_billing_error_message(Some(billing)));
    }
}
