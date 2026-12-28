//! Port of senpi packages/ai/src/utils/provider-failure-description.ts.

use crate::types::UsageLimitScope;
use crate::utils::retry::{
    ProviderStallDescriptionOptions, StallRecovery, describe_provider_stall_for_user,
    format_stall_duration, is_anthropic_third_party_billing_message, retried_sentence,
};
use regex::{Regex, RegexBuilder};
use std::sync::LazyLock;

const CLAUDE_EXTRA_USAGE_URL: &str = "https://claude.ai/settings/usage";

/// Opens the sentence an adapter adds when its own account-limit text already names the next step
/// (senpi#3615). Such text is shown as written instead of the generic switch-provider advice.
const ACCOUNT_LIMIT_NEXT_STEP_LEAD: &str = "To keep going now, ";
static RETRY_AFTER_MARKER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*\(retry-after-ms: \d+\)$").unwrap_or_else(|e| panic!("{e}")));
static OUT_OF_CREDIT_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    ci(
        r"credit[- ]balance|insufficient[_ -]quota|purchase credits|credits[-_ ]required|credits are required|out of credits?\b",
    )
});
static RESET_PATTERN: LazyLock<Regex> = LazyLock::new(|| ci(r#"\bresets?\s+([^"}\n]+)"#));

/// Whether a provider refusal is about an empty credit balance rather than a usage limit.
pub fn is_out_of_credit_message(message: &str) -> bool {
    OUT_OF_CREDIT_PATTERN.is_match(message)
}

/// Advice that takes precedence over a generic limit or reset time (senpi#3615, senpi#5518).
pub fn specific_limit_advice(
    message: &str,
    provider: &str,
    scope: UsageLimitScope,
) -> Option<String> {
    if scope == UsageLimitScope::Account && message.contains(ACCOUNT_LIMIT_NEXT_STEP_LEAD) {
        return Some(RETRY_AFTER_MARKER.replace(message, "").into_owned());
    }
    if !is_out_of_credit_message(message) {
        return None;
    }
    let scope = match scope {
        UsageLimitScope::Account => "",
        UsageLimitScope::Model => " for this model",
    };
    let space = if provider.is_empty() { "" } else { " " };
    Some(format!(
        "The {provider}{space}account is out of credit{scope}. Add credit to it, or choose another configured provider."
    ))
}

/// senpi#4329: `PROVIDER_NOT_CONFIGURED_PREFIX` from `../auth/resolve.rs`, repeated here because
/// importing the auth module would pull it into this entry's dependency graph. The description test
/// builds its input with the same prefix, so the two copies cannot drift apart.
const PROVIDER_NOT_CONFIGURED_PREFIX: &str = "Provider is not configured: ";

/// senpi#3259: the billing path is the whole story. On the direct `anthropic` provider a Claude
/// subscription token is billed as a third-party app; on the `anthropic-subscription` lane the
/// request already ran through Claude Code, so only extra usage or another model can help.
fn describe_anthropic_third_party_billing(provider: Option<&str>) -> String {
    if provider == Some("anthropic-subscription") {
        format!(
            "Anthropic billed this Claude Code request to your extra usage instead of your plan limits, and your extra usage is used up. Add extra usage at {CLAUDE_EXTRA_USAGE_URL}, or switch to another model."
        )
    } else {
        format!(
            "Anthropic billed this request to your extra usage instead of your Claude plan limits, because a Claude subscription used directly through the Anthropic API counts as a third-party app. Connect \"Anthropic Subscription (Claude Pro/Max)\" so requests run through Claude Code and use your plan limits, add extra usage at {CLAUDE_EXTRA_USAGE_URL}, or switch to another model."
        )
    }
}

pub const TURN_RETRY_SUPPRESSION_PREFIX: &str = "senpi:no-turn-retry:";

pub fn strip_turn_retry_suppression_prefix(message: &str) -> String {
    message.replace(TURN_RETRY_SUPPRESSION_PREFIX, "")
}

fn ci(pattern: &str) -> Regex {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .unwrap_or_else(|e| panic!("failure pattern: {e}"))
}

static WEBSOCKET_CLOSED_PATTERN: LazyLock<Regex> = LazyLock::new(|| ci(r"^WebSocket closed\b"));
static WEBSOCKET_ERROR_PATTERN: LazyLock<Regex> = LazyLock::new(|| ci(r"^WebSocket error$"));
static WEBSOCKET_CONNECT_TIMEOUT_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| ci(r"^WebSocket connect timeout after (\d+)ms"));

/// The fixed-overhead refusal already states its cause and what can help, so it is shown as written.
static FIXED_OVERHEAD_OVERFLOW_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| ci(r"Fixed request overhead\b.*compaction cannot reduce it"));
/// Only the bare refusal is described here: a provider that names its token counts ("prompt is too
/// long: 213462 tokens > 200000 maximum") keeps that detail on the message itself.
static BARE_PROMPT_TOO_LONG_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| ci(r"^\s*prompt (?:is )?too long(?:\s*\([^)]*\))?\s*[.!]?\s*$"));

fn recovery_sentence(recovery: StallRecovery) -> &'static str {
    match recovery {
        StallRecovery::NoFallbackConfigured => {
            "No fallback model is configured for it, so nothing could take the turn over: run /fallback to add one, or send the message again to continue from the partial reply."
        }
        StallRecovery::ChainExhausted => {
            "Every model in its fallback chain was tried as well: run /fallback to review the chain, or send the message again to continue from the partial reply."
        }
    }
}

fn transport_symptom(error_message: &str, subject: &str) -> Option<String> {
    if WEBSOCKET_CLOSED_PATTERN.is_match(error_message) {
        return Some(format!(
            "The connection to {subject} dropped before the reply finished ({error_message})."
        ));
    }
    if WEBSOCKET_ERROR_PATTERN.is_match(error_message) {
        return Some(format!(
            "The connection to {subject} reported an error before the reply finished ({error_message})."
        ));
    }
    let captures = WEBSOCKET_CONNECT_TIMEOUT_PATTERN.captures(error_message)?;
    let provider = match subject.strip_prefix("the provider") {
        Some(rest) => format!("The provider{rest}"),
        None => subject.to_owned(),
    };
    let duration = format_stall_duration(captures[1].parse().unwrap_or(u64::MAX));
    Some(format!(
        "{provider} did not accept the connection within {duration}."
    ))
}

pub fn describe_provider_failure_for_user(
    error_message: Option<&str>,
    options: &ProviderStallDescriptionOptions,
) -> Option<String> {
    let stripped = strip_turn_retry_suppression_prefix(error_message.filter(|m| !m.is_empty())?);
    let message = crate::utils::js::trim(&stripped);
    if message.is_empty() {
        return None;
    }
    if is_anthropic_third_party_billing_message(Some(message)) {
        return Some(describe_anthropic_third_party_billing(
            options
                .model
                .as_deref()
                .and_then(|model| model.split('/').next()),
        ));
    }
    if FIXED_OVERHEAD_OVERFLOW_PATTERN.is_match(message) {
        return Some(message.to_owned());
    }
    if BARE_PROMPT_TOO_LONG_PATTERN.is_match(message) {
        return Some(format!(
            "The request exceeded the model's context window ({message}). Compact the conversation, disable unused tools or connectors, start a new session, or switch to a model with a larger context window."
        ));
    }
    // The sentinel stays on the message for the classifiers that key on it; the reader gets the step
    // (senpi#4329).
    if let Some(provider) = message.strip_prefix(PROVIDER_NOT_CONFIGURED_PREFIX) {
        return Some(format!(
            "{provider} is not connected: no API key or sign-in is saved for it. Connect the provider, or choose another model."
        ));
    }
    if let Some(usage_limit) = options.usage_limit {
        let provider = options
            .model
            .as_deref()
            .and_then(|model| model.split('/').next())
            .unwrap_or_default();
        if let Some(advice) = specific_limit_advice(message, provider, usage_limit) {
            return Some(advice);
        }
        if usage_limit == UsageLimitScope::Account {
            let reset = RESET_PATTERN
                .captures(message)
                .and_then(|captures| captures.get(1))
                .map(|reset| reset.as_str().trim().trim_end_matches(['.', ';']))
                .or(options.resets_at.as_deref())
                .filter(|reset| !reset.is_empty())
                .map_or_else(String::new, |reset| format!(" (resets {reset})"));
            let space = if provider.is_empty() { "" } else { " " };
            return Some(format!(
                "The {provider}{space}account usage limit has been reached{reset}. Switch to another provider, or configure another provider in retry.fallbackChains."
            ));
        }
    }
    if let Some(stall) = describe_provider_stall_for_user(Some(message), options) {
        return Some(stall);
    }
    let subject = options.model.as_ref().map_or_else(
        || "the provider".to_owned(),
        |m| format!("the provider for {m}"),
    );
    let mut sentences = vec![transport_symptom(message, &subject)?];
    let attempts = options.attempts.unwrap_or(0);
    if attempts > 0 {
        sentences.push(retried_sentence(attempts));
    }
    if let Some(recovery) = options.recovery {
        sentences.push(recovery_sentence(recovery).to_owned());
    }
    Some(sentences.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MARKER: &str = "senpi:no-turn-retry:";

    /// "preserves detailed provider token counts on prompt-too-long errors while describing bare
    /// Prompt is too long" (senpi#8071): only the bare wording gets the context-window step.
    #[test]
    fn describes_a_bare_prompt_too_long_but_leaves_a_counted_one_to_the_provider() {
        let options = ProviderStallDescriptionOptions::default();
        assert_eq!(
            describe_provider_failure_for_user(
                Some("prompt is too long: 213462 tokens > 200000 maximum"),
                &options
            ),
            None
        );
        assert_eq!(
            describe_provider_failure_for_user(
                Some("prompt too long; exceeded max context length by 1234 tokens"),
                &options
            ),
            None
        );
        let bare = describe_provider_failure_for_user(
            Some("Prompt is too long (invalid_request)"),
            &options,
        )
        .expect("bare prompt-too-long description");
        assert!(bare.contains("Prompt is too long (invalid_request)"));
        assert!(bare.contains("context window"));
    }

    /// The fixed-overhead refusal already names its cause and remedy, so it is shown as written.
    #[test]
    fn passes_a_fixed_overhead_refusal_through_as_written() {
        let message = "senpi:no-turn-retry:Fixed request overhead (system prompt ~3000 tokens + tool schemas ~15000 tokens = about 18000 tokens) exceeds the model context window (10000 tokens); compaction cannot reduce it. Disable unused tools or connectors, reduce the system prompt, or switch to a model with a larger context window.";
        let described = describe_provider_failure_for_user(
            Some(message),
            &ProviderStallDescriptionOptions::default(),
        )
        .expect("fixed overhead description");
        assert!(described.contains("Fixed request overhead"));
        assert!(described.contains("compaction cannot reduce it"));
        assert!(!described.contains(MARKER));
    }

    /// "removes the session-internal replay marker wherever it appears"
    #[test]
    fn removes_the_session_internal_replay_marker_wherever_it_appears() {
        assert_eq!(
            strip_turn_retry_suppression_prefix(&format!("{MARKER}WebSocket error")),
            "WebSocket error"
        );
        assert_eq!(
            strip_turn_retry_suppression_prefix(&format!("{MARKER}{MARKER}rate limited")),
            "rate limited"
        );
        assert_eq!(strip_turn_retry_suppression_prefix("plain"), "plain");
    }

    /// "explains an abnormal WebSocket closure in plain language and names the next step"
    #[test]
    fn explains_an_abnormal_websocket_closure_in_plain_language_and_names_the_next_step() {
        let options = ProviderStallDescriptionOptions {
            model: Some("openai-codex/gpt-6-astra".into()),
            recovery: Some(StallRecovery::NoFallbackConfigured),
            ..Default::default()
        };
        let text = describe_provider_failure_for_user(
            Some("WebSocket closed 1006 Connection ended"),
            &options,
        );
        assert_eq!(
            text.as_deref(),
            Some(
                "The connection to the provider for openai-codex/gpt-6-astra dropped before the reply finished (WebSocket closed 1006 Connection ended). No fallback model is configured for it, so nothing could take the turn over: run /fallback to add one, or send the message again to continue from the partial reply."
            )
        );
    }

    /// "never renders the internal marker, even when the transport fault came through a lane
    /// that stamps it"
    #[test]
    fn never_renders_the_internal_marker_even_when_the_transport_fault_came_through_a_lane_that_stamps_it()
     {
        let text = describe_provider_failure_for_user(
            Some(&format!("{MARKER}WebSocket error")),
            &ProviderStallDescriptionOptions::default(),
        );
        assert_eq!(
            text.as_deref(),
            Some(
                "The connection to the provider reported an error before the reply finished (WebSocket error)."
            )
        );
        assert!(!text.expect("text").contains(MARKER));
    }

    /// "counts the same-model attempts that already failed"
    #[test]
    fn counts_the_same_model_attempts_that_already_failed() {
        let options = ProviderStallDescriptionOptions {
            attempts: Some(2),
            recovery: Some(StallRecovery::ChainExhausted),
            ..Default::default()
        };
        let text = describe_provider_failure_for_user(
            Some("WebSocket closed 1006 Connection ended"),
            &options,
        );
        assert_eq!(
            text.as_deref(),
            Some(
                "The connection to the provider dropped before the reply finished (WebSocket closed 1006 Connection ended). Retried 2 times on the same model with the same result. Every model in its fallback chain was tried as well: run /fallback to review the chain, or send the message again to continue from the partial reply."
            )
        );
    }

    /// "describes a connect timeout"
    #[test]
    fn describes_a_connect_timeout() {
        assert_eq!(
            describe_provider_failure_for_user(
                Some("WebSocket connect timeout after 15000ms"),
                &ProviderStallDescriptionOptions::default()
            )
            .as_deref(),
            Some("The provider did not accept the connection within 15s.")
        );
    }

    /// "delegates provider-stream stalls to the stall description"
    #[test]
    fn delegates_provider_stream_stalls_to_the_stall_description() {
        assert_eq!(
            describe_provider_failure_for_user(
                Some("Idle timeout waiting for provider stream after 300000ms"),
                &ProviderStallDescriptionOptions::default()
            )
            .as_deref(),
            Some(
                "The provider started the response and then went silent within 5m, so the request was cancelled."
            )
        );
    }

    /// "returns undefined for failures it has no wording for"
    #[test]
    fn returns_undefined_for_failures_it_has_no_wording_for() {
        assert_eq!(
            describe_provider_failure_for_user(
                Some("Codex error: stream ended with an error response"),
                &ProviderStallDescriptionOptions::default()
            ),
            None
        );
        assert_eq!(
            describe_provider_failure_for_user(None, &ProviderStallDescriptionOptions::default()),
            None
        );
    }

    /// senpi#4329: provider-not-configured sentinel and third-party billing guidance.
    #[test]
    fn describes_unconfigured_provider_and_third_party_billing_without_slash_model_hint() {
        assert_eq!(
            describe_provider_failure_for_user(
                Some("Provider is not configured: anthropic-subscription"),
                &ProviderStallDescriptionOptions::default()
            )
            .as_deref(),
            Some(
                "anthropic-subscription is not connected: no API key or sign-in is saved for it. Connect the provider, or choose another model."
            )
        );
        let direct = describe_provider_failure_for_user(
            Some("Third-party apps now draw from your extra usage, not your plan limits. Your extra usage balance is exhausted."),
            &ProviderStallDescriptionOptions {
                model: Some("anthropic/claude-sonnet-4-5".into()),
                ..Default::default()
            },
        )
        .expect("direct billing description");
        assert!(direct.contains("Connect \"Anthropic Subscription (Claude Pro/Max)\""));
        assert!(!direct.contains("with /model"));
    }

    /// pre-existing regression coverage kept from the initial port (connect-timeout with a
    /// named model, and the marker-only/whitespace-only body edge cases).
    #[test]
    fn describes_transport_failures() {
        let options = ProviderStallDescriptionOptions {
            attempts: Some(1),
            model: None,
            recovery: Some(StallRecovery::ChainExhausted),
            ..Default::default()
        };
        assert_eq!(
            describe_provider_failure_for_user(
                Some("senpi:no-turn-retry:WebSocket closed 1006"),
                &options
            )
            .as_deref(),
            Some(
                "The connection to the provider dropped before the reply finished (WebSocket closed 1006). Retried 1 time on the same model with the same result. Every model in its fallback chain was tried as well: run /fallback to review the chain, or send the message again to continue from the partial reply."
            )
        );
        let model = ProviderStallDescriptionOptions {
            model: Some("m".into()),
            ..Default::default()
        };
        assert_eq!(
            describe_provider_failure_for_user(
                Some("WebSocket connect timeout after 15000ms"),
                &model
            )
            .as_deref(),
            Some("The provider for m did not accept the connection within 15s.")
        );
        assert_eq!(
            describe_provider_failure_for_user(Some("boom"), &model),
            None
        );
        assert_eq!(
            describe_provider_failure_for_user(Some(" senpi:no-turn-retry: "), &model),
            None
        );
        assert!(
            describe_provider_failure_for_user(
                Some("Idle timeout waiting for provider stream after 500ms"),
                &model
            )
            .is_some()
        );
    }

    const CREDIT_BALANCE: &str = r#"400 {"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."}}"#;

    /// "an out-of-credit refusal is not worded as a usage limit (senpi#5518)": "names the empty
    /// credit balance and its remedy"
    #[test]
    fn names_the_empty_credit_balance_and_its_remedy() {
        let text = describe_provider_failure_for_user(
            Some(CREDIT_BALANCE),
            &ProviderStallDescriptionOptions {
                model: Some("anthropic/claude-opus-5".into()),
                usage_limit: Some(UsageLimitScope::Account),
                ..Default::default()
            },
        );
        assert_eq!(
            text.as_deref(),
            Some(
                "The anthropic account is out of credit. Add credit to it, or choose another configured provider."
            )
        );
    }

    /// "words other credit exhaustion the same way"
    #[test]
    fn words_other_credit_exhaustion_the_same_way() {
        for raw in [
            "insufficient_quota: You exceeded your current quota, please check your plan and billing details.",
            "402 Payment Required: credits are required to use this model",
            "CREDITS_REQUIRED",
            "Out of credits.",
        ] {
            let text = describe_provider_failure_for_user(
                Some(raw),
                &ProviderStallDescriptionOptions {
                    model: Some("openai/gpt-6".into()),
                    usage_limit: Some(UsageLimitScope::Account),
                    ..Default::default()
                },
            )
            .expect("credit description");
            assert!(text.contains("account is out of credit"), "{raw}: {text}");
        }
    }

    /// "keeps the usage-limit wording for a real usage limit (control)"
    #[test]
    fn keeps_the_usage_limit_wording_for_a_real_usage_limit() {
        let options = ProviderStallDescriptionOptions {
            model: Some("anthropic-subscription/claude-opus-5".into()),
            usage_limit: Some(UsageLimitScope::Account),
            resets_at: Some("Tue 2pm".into()),
            ..Default::default()
        };
        for (raw, reset) in [
            ("You've hit your weekly limit · resets Mon 9am", "Mon 9am"),
            ("You've hit your weekly limit", "Tue 2pm"),
        ] {
            let text = describe_provider_failure_for_user(Some(raw), &options)
                .expect("usage limit description");
            assert!(text.contains(&format!(
                "account usage limit has been reached (resets {reset})"
            )));
        }
    }

    #[test]
    fn a_model_limit_without_credit_exhaustion_is_not_an_account_limit() {
        let options = ProviderStallDescriptionOptions {
            usage_limit: Some(UsageLimitScope::Model),
            ..Default::default()
        };
        assert_eq!(
            describe_provider_failure_for_user(Some("Model usage limit reached"), &options),
            None
        );
    }

    /// A caller whose account-limit text already names the next step keeps it as written, with the
    /// retry marker removed (senpi#3615).
    #[test]
    fn keeps_account_limit_next_step_text_without_the_retry_marker() {
        let text = describe_provider_failure_for_user(
            Some("To keep going now, purchase credits (retry-after-ms: 45000)"),
            &ProviderStallDescriptionOptions {
                model: Some("anthropic/claude-opus-5".into()),
                usage_limit: Some(UsageLimitScope::Account),
                ..Default::default()
            },
        );
        assert_eq!(text.as_deref(), Some("To keep going now, purchase credits"));
    }
}
