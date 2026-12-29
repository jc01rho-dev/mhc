//! Port of senpi packages/ai/src/utils/stop-details.ts.

#[cfg(test)]
use crate::types::Usage;
use crate::types::{AssistantMessage, AssistantStopDetails, ContentBlock, StopReason};
use regex::Regex;
use std::sync::LazyLock;

static ANTHROPIC_POLICY_REFUSAL_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)This request triggered restrictions on .+? and was blocked under Anthropic's Usage Policy\b")
        .unwrap_or_else(|e| panic!("{e}"))
});
/// The safeguards notice Claude Code reports as an API-error frame ("'<model>'s safeguards flagged
/// this message", "Cyber safeguards flagged this session"), senpi#7989.
static SAFEGUARDS_REFUSAL_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)\bsafeguards flagged this (?:message|session)\b")
        .unwrap_or_else(|e| panic!("{e}"))
});
/// OpenAI's cyber-flag wording for a content-policy block delivered as error text (senpi#3898).
static CYBER_FLAG_REFUSAL_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)\bflagged for possible cybersecurity risk\b")
        .unwrap_or_else(|e| panic!("{e}"))
});

/// Typed details for a stop the provider's policy caused, from the reason as the provider reported it: OpenAI-compatible
/// completions, Responses, Gemini, and Bedrock (senpi#9570). Reasons that say something else went wrong (a malformed
/// call, recitation) are not here.
pub fn policy_stop_details(raw_stop_reason: Option<&str>) -> Option<AssistantStopDetails> {
    matches!(
        raw_stop_reason,
        Some(
            "content_filter"
                | "incomplete.content_filter"
                | "SAFETY"
                | "PROHIBITED_CONTENT"
                | "BLOCKLIST"
                | "SPII"
                | "guardrail_intervened"
                | "content_filtered"
        )
    )
    .then_some(AssistantStopDetails::Refusal { explanation: None })
}

/// Error text of an OpenAI-compatible `finish_reason: content_filter` stop.
pub const CONTENT_FILTER_STOP_MESSAGE: &str = "Provider finish_reason: content_filter";

/// A refusal (typed classifier details, or an OpenAI-compatible `content_filter` finish) that
/// stopped the turn before any text or tool call. The classifier judged the context, not a reply,
/// so resending the same context gets the same verdict; only a changed context can pass.
pub fn is_pre_output_refusal(message: &AssistantMessage) -> bool {
    let refused = is_classifier_refusal(message)
        || (message.stop_reason == StopReason::Error
            && message.error_message.as_deref() == Some(CONTENT_FILTER_STOP_MESSAGE));
    refused
        && !message.content.iter().any(|block| match block {
            ContentBlock::Text(text) => !text.text.trim().is_empty(),
            ContentBlock::ToolCall(_) => true,
            _ => false,
        })
}

/// The provider error wording of a policy block delivered without typed stop details (senpi#7989).
pub fn message_has_policy_refusal_wording(text: &str) -> bool {
    ANTHROPIC_POLICY_REFUSAL_PATTERN.is_match(text)
        || SAFEGUARDS_REFUSAL_PATTERN.is_match(text)
        || CYBER_FLAG_REFUSAL_PATTERN.is_match(text)
}

/// Returns true when an assistant response is a provider policy refusal: the model declined the
/// content, which no retry or other model recovers (senpi#7989). Only provider stop/error fields are
/// read, never message content or tool output: typed stop details decide first; the wording is matched
/// only in the error text of a provider error, so a reply or tool result that quotes it is never a
/// refusal, and a locally-marked failure is never a classifier's.
pub fn is_classifier_refusal(message: &AssistantMessage) -> bool {
    if message.stop_reason != StopReason::Error && message.stop_reason != StopReason::ToolUse {
        return false;
    }
    if matches!(
        message.stop_details,
        Some(AssistantStopDetails::Refusal { .. } | AssistantStopDetails::Sensitive)
    ) {
        return true;
    }
    // Recorded before its route marked it.
    if message.stop_reason == StopReason::Error
        && policy_stop_details(message.raw_stop_reason.as_deref()).is_some()
    {
        return true;
    }
    let Some(text) = message.error_message.as_deref() else {
        return false;
    };
    if message.stop_reason != StopReason::Error
        || message.failure_source == Some(crate::types::AssistantFailureSource::Local)
    {
        return false;
    }
    message_has_policy_refusal_wording(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANTHROPIC_POLICY_REFUSAL: &str = "This request triggered restrictions on violative cyber content and was blocked under Anthropic's Usage Policy. To learn more, see https://platform.claude.com/docs/en/build-with-claude/refusals-and-fallback.";

    /// Port of `fauxAssistantMessage("", options)` (providers/faux.ts): a plain builder over the
    /// faux provider's zero-usage default, no wire/registration machinery involved.
    fn message(
        stop: StopReason,
        error: Option<&str>,
        details: Option<AssistantStopDetails>,
    ) -> AssistantMessage {
        AssistantMessage {
            error_cause: None,
            prompt_cache_breakpoint: None,
            prompt_cache_diagnostics: None,
            thinking_level: None,
            provider_diagnostic: None,
            content: Vec::new(),
            api: "faux".into(),
            provider: "faux".into(),
            model: "faux-1".into(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: stop,
            stop_details: details,
            deferred: None,
            error_message: error.map(str::to_owned),
            abort_source: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp: 0,
            failure_source: None,
            credential_served_recently: None,
            timing: None,
        }
    }

    // "maps Anthropic refusal and sensitive stops to typed error details" and
    // "leaves successful and length-limited Anthropic stops unclassified" (stop-details.test.ts)
    // drive `streamAnthropic(...).result()` over a faked SSE `Response` through
    // `api/anthropic-messages.ts` end to end - real wire/SSE parsing owned by todos 10-13's api/.
    // "passes classifier details through faux error stream events and excludes them from retry"
    // drives `registerFauxProvider()` + `stream()` through the provider registry/dispatch in
    // `providers/faux.ts` and `compat.ts` - owned by todos 10-13's providers/. All three are
    // excluded here; `is_classifier_refusal`'s own logic is fully covered by the four tests below.

    #[test]
    fn recognizes_typed_classifier_details_on_error_and_tool_use_stops() {
        let classifier_refusal = message(
            StopReason::Error,
            None,
            Some(AssistantStopDetails::Refusal { explanation: None }),
        );
        let classifier_sensitive = message(
            StopReason::Error,
            None,
            Some(AssistantStopDetails::Sensitive),
        );
        let tool_use_refusal = message(
            StopReason::ToolUse,
            Some(ANTHROPIC_POLICY_REFUSAL),
            Some(AssistantStopDetails::Refusal {
                explanation: Some(ANTHROPIC_POLICY_REFUSAL.into()),
            }),
        );
        let non_error = message(
            StopReason::Stop,
            None,
            Some(AssistantStopDetails::Refusal { explanation: None }),
        );
        let absent = message(StopReason::Error, None, None);

        assert!(is_classifier_refusal(&classifier_refusal));
        assert!(is_classifier_refusal(&classifier_sensitive));
        assert!(is_classifier_refusal(&tool_use_refusal));
        assert!(!is_classifier_refusal(&non_error));
        assert!(!is_classifier_refusal(&absent));
    }

    #[test]
    fn a_refusal_counts_as_pre_output_only_while_nothing_was_produced() {
        let content_filter = message(StopReason::Error, Some(CONTENT_FILTER_STOP_MESSAGE), None);
        let typed = message(
            StopReason::Error,
            None,
            Some(AssistantStopDetails::Refusal { explanation: None }),
        );
        let mut after_text = content_filter.clone();
        after_text
            .content
            .push(ContentBlock::Text(crate::types::TextContent {
                text: "partial answer".into(),
                ..Default::default()
            }));
        let other_error = message(
            StopReason::Error,
            Some("Provider finish_reason: network_error"),
            None,
        );

        assert!(is_pre_output_refusal(&content_filter));
        assert!(is_pre_output_refusal(&typed));
        assert!(!is_pre_output_refusal(&after_text));
        assert!(!is_pre_output_refusal(&other_error));
    }

    #[test]
    fn recognizes_the_legacy_anthropic_policy_block_when_typed_details_are_absent() {
        let refusal = message(
            StopReason::Error,
            Some(&format!(
                "{ANTHROPIC_POLICY_REFUSAL} API integrators: you can reduce refusals for your users by configuring a fallback model."
            )),
            None,
        );
        assert!(is_classifier_refusal(&refusal));
    }

    /// senpi packages/ai stop-details.ts (senpi#7989): the safeguards notice and OpenAI's cyber-flag
    /// wording arrive as untyped error text and are still policy refusals.
    #[test]
    fn recognizes_the_safeguards_notice_and_the_cyber_flag_wording() {
        for text in [
            "Cyber safeguards flagged this message. (invalid_request)",
            "claude's safeguards flagged this session",
            "This request was flagged for possible cybersecurity risk.",
        ] {
            let refusal = message(StopReason::Error, Some(text), None);
            assert!(is_classifier_refusal(&refusal), "{text}");
        }
    }

    /// senpi#7989: the wording is matched only in the error text of a provider error. A tool-use stop
    /// carrying the words, and a locally-marked failure, are never classifier refusals.
    #[test]
    fn the_wording_never_turns_a_tool_use_stop_or_a_local_failure_into_a_refusal() {
        let tool_use = message(
            StopReason::ToolUse,
            Some("Cyber safeguards flagged this message."),
            None,
        );
        assert!(!is_classifier_refusal(&tool_use));
        let mut local = tool_use;
        local.stop_reason = StopReason::Error;
        local.failure_source = Some(crate::types::AssistantFailureSource::Local);
        assert!(!is_classifier_refusal(&local));
        let mut provider = local;
        provider.failure_source = None;
        assert!(is_classifier_refusal(&provider));
    }

    /// senpi#7989 (7989-policy-wording-provider-fields-only.test.ts): a complete reply whose text quotes the
    /// safeguards notice is ordinary content, never a refusal.
    #[test]
    fn a_reply_quoting_the_wording_is_not_a_refusal() {
        let reply = message(
            StopReason::Stop,
            Some("The log line reads: Cyber safeguards flagged this message."),
            None,
        );
        assert!(!is_classifier_refusal(&reply));
        assert!(!is_pre_output_refusal(&reply));
    }

    #[test]
    fn does_not_infer_refusal_from_ordinary_anthropic_policy_documentation_errors() {
        let ordinary_policy_error = message(
            StopReason::Error,
            Some(
                "Provider configuration failed. Review Anthropic's Usage Policy at https://platform.claude.com/docs/en/build-with-claude/refusals-and-fallback.",
            ),
            None,
        );
        assert!(!is_classifier_refusal(&ordinary_policy_error));
    }

    /// senpi#9570: a session written before its route marked the refusal holds only the provider's stop reason.
    #[test]
    fn recognizes_a_recorded_refusal_by_the_providers_stop_reason() {
        let recorded = |raw: &str, stop| AssistantMessage {
            raw_stop_reason: Some(raw.into()),
            ..message(stop, None, None)
        };
        for raw in ["content_filter", "incomplete.content_filter", "SAFETY"] {
            assert!(
                is_classifier_refusal(&recorded(raw, StopReason::Error)),
                "{raw}"
            );
        }
        for raw in ["network_error", "RECITATION", "OTHER"] {
            assert!(
                !is_classifier_refusal(&recorded(raw, StopReason::Error)),
                "{raw}"
            );
        }
        assert!(!is_classifier_refusal(&recorded(
            "content_filter",
            StopReason::Stop
        )));
    }

    /// Covers the `isClassifierRefusal` assertions of "leaves successful and length-limited
    /// Anthropic stops unclassified"; the `stopReason`/`stopDetails` SSE-derived assertions in
    /// that TS case need `streamAnthropic` (api/, todos 10-13) and are excluded.
    #[test]
    fn leaves_successful_and_length_limited_stops_unclassified() {
        let completed = message(StopReason::Stop, None, None);
        let length_limited = message(StopReason::Length, None, None);
        assert!(!is_classifier_refusal(&completed));
        assert!(!is_classifier_refusal(&length_limited));
    }
}
