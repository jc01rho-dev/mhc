use regex::Regex;
use std::sync::OnceLock;

pub fn is_billing_error_message(message: Option<&str>) -> bool {
    static PATTERN: OnceLock<Result<Regex, regex::Error>> = OnceLock::new();
    // senpi#4712: a pool refusal's account names are display-only, so they are never classified.
    let message = super::classification_text::fallback_classification_text(message);
    message.is_some_and(|message| PATTERN.get_or_init(||Regex::new(r"(?i)credit[- ]balance|insufficient[_ -]quota|\bbilling\b|purchase credits|credits[-_ ]required|credits are required|usage_limit_reached|usage_not_included|usage limit has been reached")).as_ref().is_ok_and(|pattern|pattern.is_match(&message)))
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
