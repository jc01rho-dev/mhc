//! Port of senpi `packages/coding-agent/src/core/retry-fallback/classification-text.ts` (senpi#4712).
//!
//! A Claude pool refusal lists the account names it could not use, and an account may be named
//! `billing-team` or `Opus weekly limit`. Read as classifier input, such a name turns an
//! authentication error into a billing or usage-limit fallback. This module keeps only the fixed
//! prelude the pool renderer writes and its trailing retry marker; the account list in between
//! never reaches a classifier.

use std::borrow::Cow;

/// The fixed first line of a pool refusal whose accounts are all blocked (senpi
/// `CLAUDE_POOL_BLOCKED_HEADING`). The reason in parentheses follows it.
pub const CLAUDE_POOL_BLOCKED_HEADING: &str =
    "All Claude accounts for anthropic-subscription are currently blocked (";

/// The fixed lead of a pool refusal that names one model's usage limit (senpi
/// `CLAUDE_POOL_MODEL_LIMIT_LEAD`).
pub const CLAUDE_POOL_MODEL_LIMIT_LEAD: &str =
    "All Anthropic Subscription accounts have hit the usage limit for model ";

/// The trailing ` (retry-after-ms: N)` marker a pool refusal ends with, when it ends with one.
fn trailing_retry_marker(text: &str) -> &str {
    const DELIM: &str = " (retry-after-ms: ";
    text.rsplit_once(DELIM)
        .filter(|(_, tail)| {
            tail.strip_suffix(')').is_some_and(|digits| {
                !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
            })
        })
        .map_or("", |(_, tail)| {
            // The marker is the delimiter plus the digits and closing paren.
            &text[text.len() - DELIM.len() - tail.len()..]
        })
}

/// senpi `fallbackClassificationText`: the text a fallback classifier may read. A pool refusal keeps
/// its fixed heading (with the optional model-limit prelude) and its trailing retry marker; every
/// account label between them is display-only. Any other text is classified as written.
pub fn fallback_classification_text(text: Option<&str>) -> Option<Cow<'_, str>> {
    let text = text?;
    let Some(first_break) = text.find('\n') else {
        return Some(Cow::Borrowed(text));
    };
    let heading_start = if text.starts_with(CLAUDE_POOL_MODEL_LIMIT_LEAD) {
        first_break + 1
    } else {
        0
    };
    if !text[heading_start..].starts_with(CLAUDE_POOL_BLOCKED_HEADING) {
        return Some(Cow::Borrowed(text));
    }
    let Some(heading_end) = text[heading_start..]
        .find('\n')
        .map(|index| heading_start + index)
    else {
        return Some(Cow::Borrowed(text));
    };
    // Account labels can hold arbitrary text, line breaks included, so neither a delimiter nor a retry
    // hint is searched for inside the list: the renderer always puts its own marker after the footer.
    Some(Cow::Owned(format!(
        "{}{}",
        &text[..heading_end],
        trailing_retry_marker(text)
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_text_is_classified_as_written() {
        assert_eq!(
            fallback_classification_text(Some("429 rate limit exceeded")).as_deref(),
            Some("429 rate limit exceeded")
        );
        assert_eq!(fallback_classification_text(None), None);
        // A line break alone does not make it a pool refusal.
        assert_eq!(
            fallback_classification_text(Some("HTTP 401\nunauthorized")).as_deref(),
            Some("HTTP 401\nunauthorized")
        );
    }

    /// The account names a pool refusal lists are display-only: an account called `billing-team` or
    /// `Opus weekly limit` must not turn an authentication error into a billing or limit fallback.
    #[test]
    fn a_pool_refusal_keeps_only_its_heading_and_retry_marker() {
        let refusal = format!(
            "{CLAUDE_POOL_BLOCKED_HEADING}authentication error).\n  account 'billing-team': auth_error\n  account 'Opus weekly limit': rate_limit\n  /login anthropic-subscription - re-authenticate to refresh the blocked account\n  /claude-account list - inspect account states (retry-after-ms: 60000)"
        );
        let classified = fallback_classification_text(Some(&refusal)).expect("some");
        assert_eq!(
            classified.as_ref(),
            "All Claude accounts for anthropic-subscription are currently blocked (authentication error). (retry-after-ms: 60000)"
        );
        assert!(!classified.contains("billing-team"), "{classified}");
        assert!(!classified.contains("Opus weekly limit"), "{classified}");
    }

    /// A model-limit refusal puts its fixed lead on the first line and the heading on the second.
    #[test]
    fn a_model_limit_refusal_keeps_its_lead() {
        let refusal = format!(
            "{CLAUDE_POOL_MODEL_LIMIT_LEAD}opus-4.\n{CLAUDE_POOL_BLOCKED_HEADING}rate limit or auth errors).\n  account 'usage limit': blocked"
        );
        assert_eq!(
            fallback_classification_text(Some(&refusal))
                .expect("some")
                .as_ref(),
            "All Anthropic Subscription accounts have hit the usage limit for model opus-4.\nAll Claude accounts for anthropic-subscription are currently blocked (rate limit or auth errors)."
        );
    }

    /// A refusal with no footer and no marker still keeps its heading, and a heading with no break after
    /// it is not a shape the renderer writes.
    #[test]
    fn a_refusal_without_a_footer_keeps_its_heading() {
        let refusal = format!("{CLAUDE_POOL_BLOCKED_HEADING}auth error).");
        assert_eq!(
            fallback_classification_text(Some(&refusal))
                .expect("some")
                .as_ref(),
            refusal.as_str()
        );
    }
}
