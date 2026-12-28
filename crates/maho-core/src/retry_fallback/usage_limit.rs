use maho_ai::types::{AssistantErrorCause, AssistantMessage, UsageLimitScope};
use maho_ai::utils::provider_failure_description::{
    is_out_of_credit_message, specific_limit_advice, strip_turn_retry_suppression_prefix,
};
use serde_json::Value;

pub fn usage_limit_scope(message: &AssistantMessage) -> Option<UsageLimitScope> {
    // Only a usage_limit cause carries a scope; a model_config cause has none (senpi c2bef0ffa4).
    message.error_cause.as_ref().and_then(|cause| match cause {
        AssistantErrorCause::UsageLimit { scope } => Some(*scope),
        _ => None,
    })
}

// Subscription limit prose that carries no quota/billing keyword, e.g. Claude's "You've hit your session
// limit · resets 3pm" and the SDK terminal reasons.
static SUBSCRIPTION_LIMIT_PATTERN: std::sync::LazyLock<Option<regex::Regex>> =
    std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\bhit\s+your\b[^.]*\blimit\b|\b(?:session|weekly|monthly|daily|hourly|\d+[- ]hour|usage)\s+limit\b|\bblocking_limit\b|\brapid_refill_breaker\b").ok()
    });
// A plan cap that tells the user to switch models (senpi#2660). An ordinary "rate limit exceeded" stays transient.
static PLAN_MODEL_LIMIT_PATTERN: std::sync::LazyLock<Option<regex::Regex>> =
    std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\breached\b[^.]*\b(?:free|plan|tier|model)\b[^.]*\blimit\b[\s\S]*\bswitch to (?:a |an )?(?:different|another) model\b").ok()
    });
static MODEL_SCOPE_PATTERN: std::sync::LazyLock<Option<regex::Regex>> =
    std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\bmodels?\b|\bpremium\b|\b(?:opus|sonnet|haiku|fable|mythos)\b")
            .ok()
    });

fn pattern_matches(pattern: &std::sync::LazyLock<Option<regex::Regex>>, text: &str) -> bool {
    pattern
        .as_ref()
        .is_some_and(|pattern| pattern.is_match(text))
}

/// senpi `usageLimitScope(errorMessage)`: who a usage limit named only in prose binds. `Model`: the provider
/// refused this model only; `Account`: the credential itself is spent.
pub fn usage_limit_scope_text(error_message: Option<&str>) -> Option<UsageLimitScope> {
    // senpi#4712: a pool refusal's account names are display-only, so they are never classified.
    let classified = super::classification_text::fallback_classification_text(error_message);
    let error_message = classified.as_deref()?;
    // Claude Code's "You've reached your Fable limit. Switch to another model" names the family it binds.
    if crate::credential_pool::model_scope::rate_limit_model_family(error_message).is_some() {
        return Some(UsageLimitScope::Model);
    }
    let limited = super::circuit_probes::is_quota_exhaustion_message(Some(error_message))
        || super::billing::is_billing_error_message(Some(error_message))
        || pattern_matches(&SUBSCRIPTION_LIMIT_PATTERN, error_message)
        || pattern_matches(&PLAN_MODEL_LIMIT_PATTERN, error_message);
    if !limited {
        return None;
    }
    Some(limit_scope_for_text(error_message))
}

fn limit_scope_for_text(text: &str) -> UsageLimitScope {
    if pattern_matches(&MODEL_SCOPE_PATTERN, text) {
        UsageLimitScope::Model
    } else {
        UsageLimitScope::Account
    }
}

/// Infer scope only for credit refusals at presentation time, without changing retry routing.
pub fn credit_refusal_scope(raw: Option<&str>) -> Option<UsageLimitScope> {
    let text = super::classification_text::fallback_classification_text(raw)?;
    is_out_of_credit_message(&text).then(|| limit_scope_for_text(&text))
}

/// The notice clause naming what hit the limit, or `None` when no usage limit caused the switch.
pub fn usage_limit_cause(from: &str, limit: Option<UsageLimitScope>) -> Option<String> {
    match limit? {
        UsageLimitScope::Model => Some(format!("{from} hit its usage limit")),
        UsageLimitScope::Account => {
            let provider = from
                .split_once('/')
                .map(|(provider, _)| provider)
                .filter(|p| !p.is_empty())
                .unwrap_or(from);
            Some(format!(
                "the {provider} account hit its usage limit, so its other models were skipped"
            ))
        }
    }
}

pub fn describe_usage_limit_message(message: &AssistantMessage) -> AssistantMessage {
    let mut projected = message.clone();
    if message.error_cause.is_none()
        && message.stop_reason == maho_ai::types::StopReason::Error
        && let Some(scope) = credit_refusal_scope(message.error_message.as_deref())
    {
        projected.error_cause = Some(AssistantErrorCause::UsageLimit { scope });
    }
    match usage_limit_scope(&projected) {
        Some(UsageLimitScope::Account) => {
            if let Some(raw) = message
                .error_message
                .as_deref()
                .filter(|raw| !raw.is_empty())
            {
                projected.error_message = Some(describe_account_limit(&message.provider, raw));
            }
        }
        Some(UsageLimitScope::Model) | None => {}
    }
    projected
}

/// The account-limit advice for `provider`, carrying the reset time named in `raw` when there is one.
fn describe_account_limit(provider: &str, raw: &str) -> String {
    let raw = strip_turn_retry_suppression_prefix(raw);
    if let Some(advice) = specific_limit_advice(raw.trim(), provider, UsageLimitScope::Account) {
        advice
    } else {
        let reset = raw.split_whitespace().collect::<Vec<_>>();
        let reset = reset
            .iter()
            .position(|word| {
                word.eq_ignore_ascii_case("reset") || word.eq_ignore_ascii_case("resets")
            })
            .map(|index| reset[index.saturating_add(1)..].join(" "))
            .map(|reset| {
                reset
                    .split(['"', '}', '\n'])
                    .next()
                    .unwrap_or_default()
                    .trim_end_matches(['.', ';'])
                    .trim()
                    .to_owned()
            })
            .filter(|reset| !reset.is_empty())
            .map(|reset| format!(" (resets {reset})"))
            .unwrap_or_default();
        format!(
            "The {provider} account usage limit has been reached{reset}. Switch to another provider with /model, or configure another provider in retry.fallbackChains."
        )
    }
}

/// senpi `AccountUsageLimitError` (senpi#7843, senpi#7870): a spent account with nowhere to route.
/// `resets_at` is the epoch ms the provider stated the limit resets at (a guessed hold never sets
/// it), so an RPC client can say when it lifts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountUsageLimitRefusal {
    pub message: String,
    pub resets_at: Option<i64>,
}

impl AccountUsageLimitRefusal {
    /// The `errorCode` an RPC refusal answers with (senpi#7843).
    pub const CODE: &'static str = "account_usage_limit";
}

/// The provider whose account advice `text` is, when it has the shape `describe_account_limit` writes.
/// A binding that only receives the failure as a string uses it to recover the refusal's code.
pub fn account_advice_provider(text: &str) -> Option<String> {
    let rest = text.strip_prefix("The ")?;
    let provider = if let Some(provider) = rest.strip_suffix(
        " account is out of credit. Add credit to it, or choose another configured provider.",
    ) {
        provider
    } else {
        let (provider, suffix) = rest.split_once(" account usage limit has been reached")?;
        if !suffix.contains(". Switch to another provider with /model") {
            return None;
        }
        provider
    };
    (!provider.is_empty()).then(|| provider.to_owned())
}

/// senpi `AccountUsageLimitError`: a spent account with nowhere to route, phrased as the account advice.
pub fn account_usage_limit_error(provider: &str, raw: Option<&str>) -> String {
    account_usage_limit_refusal(provider, raw, None).message
}

/// The refusal `provider` answers with when `raw` (the spent account's own error) names no usable model:
/// the advice of `describe_account_limit`, plus `resets_at` - the epoch ms the account's stated hold
/// lifts at (senpi#7870). `None` when the hold's length was a guessed default.
pub fn account_usage_limit_refusal(
    provider: &str,
    raw: Option<&str>,
    resets_at: Option<f64>,
) -> AccountUsageLimitRefusal {
    AccountUsageLimitRefusal {
        message: describe_account_limit(
            provider,
            raw.filter(|raw| !raw.is_empty())
                .unwrap_or("usage limit reached"),
        ),
        resets_at: resets_at
            .filter(|at| at.is_finite() && *at > 0.0)
            .map(|at| {
                // Epoch ms fits i64 for any instant a provider could state; a wild clock saturates.
                at as i64
            }),
    }
}

pub fn describe_usage_limit_entry(mut entry: Value) -> Value {
    if entry["type"] == "message"
        && entry["message"]["role"] == "assistant"
        && let Ok(message) = serde_json::from_value::<AssistantMessage>(entry["message"].clone())
    {
        let projected = describe_usage_limit_message(&message);
        if projected.error_message != message.error_message {
            entry["message"]["errorMessage"] =
                projected.error_message.map_or(Value::Null, Value::String);
        }
    }
    entry
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_usage_limit_prose_by_scope() {
        assert_eq!(
            usage_limit_scope_text(Some("You've hit your session limit · resets 3pm")),
            Some(UsageLimitScope::Account)
        );
        assert_eq!(
            usage_limit_scope_text(Some("insufficient_quota")),
            Some(UsageLimitScope::Account)
        );
        assert_eq!(
            usage_limit_scope_text(Some("Premium models are not included: usage limit reached")),
            Some(UsageLimitScope::Model)
        );
        assert_eq!(
            usage_limit_scope_text(Some(
                "Reached free model rate limit. Upgrade, or switch to a different model."
            )),
            Some(UsageLimitScope::Model)
        );
        assert_eq!(
            usage_limit_scope_text(Some("429 rate limit exceeded")),
            None
        );
        assert_eq!(usage_limit_scope_text(None), None);
    }

    #[test]
    fn names_what_hit_the_limit() {
        assert_eq!(
            usage_limit_cause("openai/gpt-5", Some(UsageLimitScope::Model)).as_deref(),
            Some("openai/gpt-5 hit its usage limit")
        );
        assert_eq!(
            usage_limit_cause("openai/gpt-5", Some(UsageLimitScope::Account)).as_deref(),
            Some("the openai account hit its usage limit, so its other models were skipped")
        );
        assert_eq!(usage_limit_cause("openai/gpt-5", None), None);
    }

    #[test]
    fn usage_projection_preserves_cause_and_identity_without_classifying_text() {
        // Given
        let mut message = maho_ai::providers::faux::faux_assistant_message("", Default::default());
        message.error_message = Some("diagnostic".into());
        message.error_cause = Some(AssistantErrorCause::UsageLimit {
            scope: UsageLimitScope::Account,
        });
        let original = serde_json::json!({"type":"message", "id":"entry", "parentId":"parent", "message":message});
        // When
        let projected = describe_usage_limit_entry(original.clone());
        // Then
        assert_eq!(projected["id"], original["id"]);
        assert_eq!(projected["parentId"], original["parentId"]);
        assert_eq!(
            projected["message"]["errorCause"],
            original["message"]["errorCause"]
        );
        assert_ne!(
            projected["message"]["errorMessage"],
            original["message"]["errorMessage"]
        );
        message.error_cause = None;
        message.error_message = Some("usage_limit_reached".into());
        assert!(usage_limit_scope(&message).is_none());
        assert_eq!(describe_usage_limit_message(&message), message);
        message.error_cause = Some(AssistantErrorCause::UsageLimit {
            scope: UsageLimitScope::Model,
        });
        assert_eq!(describe_usage_limit_message(&message), message);
    }

    /// senpi#7870: the refusal carries the reset instant the account's hold stated, and none for a
    /// guessed hold, so a client is never told a time the provider did not give.
    #[test]
    fn the_refusal_carries_the_stated_reset_and_the_code() {
        let stated = account_usage_limit_refusal(
            "anthropic-subscription",
            Some("You've hit your session limit · resets 3pm"),
            Some(1_800_000_000_000.0),
        );
        assert_eq!(
            stated.message,
            "The anthropic-subscription account usage limit has been reached (resets 3pm). Switch to another provider with /model, or configure another provider in retry.fallbackChains."
        );
        assert_eq!(stated.resets_at, Some(1_800_000_000_000));
        assert_eq!(AccountUsageLimitRefusal::CODE, "account_usage_limit");
        // A hold whose length was a guessed default states no instant.
        let guessed = account_usage_limit_refusal("faux", Some("usage limit reached"), None);
        assert_eq!(guessed.resets_at, None);
        // The thin wrapper stays the message alone.
        assert_eq!(
            account_usage_limit_error("faux", Some("usage limit reached")),
            guessed.message
        );
    }

    /// The code is recoverable from the advice text alone, for a binding that only receives the string.
    #[test]
    fn the_account_advice_names_its_provider() {
        let advice = account_usage_limit_error("faux", Some("usage limit reached"));
        assert_eq!(account_advice_provider(&advice).as_deref(), Some("faux"));
        assert_eq!(
            account_advice_provider(
                "The anthropic-subscription account usage limit has been reached (resets 3:20am). Switch to another provider with /model, or configure another provider in retry.fallbackChains."
            )
            .as_deref(),
            Some("anthropic-subscription")
        );
        assert_eq!(
            account_advice_provider(
                "The anthropic account is out of credit. Add credit to it, or choose another configured provider."
            )
            .as_deref(),
            Some("anthropic")
        );
        assert_eq!(
            account_advice_provider("Authentication failed for \"faux\"."),
            None
        );
    }

    /// senpi#5518: an out-of-credit refusal is not worded as an account usage limit.
    #[test]
    fn an_out_of_credit_refusal_is_not_worded_as_a_usage_limit() {
        let mut message = maho_ai::providers::faux::faux_assistant_message("", Default::default());
        message.provider = "anthropic".into();
        message.model = "claude-opus-5".into();
        message.error_message = Some(
            r#"400 {"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."}}"#
                .into(),
        );
        message.error_cause = Some(AssistantErrorCause::UsageLimit {
            scope: UsageLimitScope::Account,
        });
        let described = describe_usage_limit_message(&message);
        assert_eq!(
            described.error_message.as_deref(),
            Some(
                "The anthropic account is out of credit. Add credit to it, or choose another configured provider."
            )
        );
    }

    /// senpi c2bef0ffa4: a model_config cause is not a usage limit and yields no scope.
    #[test]
    fn a_model_config_cause_yields_no_scope() {
        let mut message = maho_ai::providers::faux::faux_assistant_message("", Default::default());
        message.error_message = Some("unknown model".into());
        message.error_cause = Some(AssistantErrorCause::ModelConfig {
            model: "m".into(),
            pool_empty: None,
        });
        assert!(usage_limit_scope(&message).is_none());
        assert_eq!(describe_usage_limit_message(&message), message);
    }
}
