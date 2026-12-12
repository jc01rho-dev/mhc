//! Port of senpi packages/coding-agent/src/core/retry-fallback/upstream.ts.
//!
//! Which upstream vendor serves a model, and which vendor a failure names, so a usage limit or billing
//! failure on a gateway provider (one provider name routing to several vendors' accounts) holds only the
//! upstream that failed (senpi#4577). Unknown stays `None`: the caller then keeps the account-wide hold.

use std::sync::LazyLock;

use regex::Regex;

struct Upstream {
    name: &'static str,
    named: Regex,
    family: Regex,
}

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("static upstream pattern")
}

static UPSTREAMS: LazyLock<[Upstream; 2]> = LazyLock::new(|| {
    [
        Upstream {
            name: "anthropic",
            named: pattern(r"(?i)\banthropic\b"),
            family: pattern(
                r"(?i)(?:^|[^a-z])(?:claude|opus|sonnet|haiku|fable|mythos)(?:[^a-z]|$)",
            ),
        },
        Upstream {
            name: "openai",
            named: pattern(r"(?i)\bopenai\b"),
            family: pattern(r"(?i)(?:^|[^a-z])(?:gpt|chatgpt|codex|o\d)(?:[^a-z]|$)"),
        },
    ]
});

/// The vendor behind a model id: its `vendor/` prefix when it names a known vendor, else its family name.
pub fn model_upstream(model_id: &str) -> Option<&'static str> {
    let prefix = model_id
        .split_once('/')
        .map(|(prefix, _)| prefix.to_lowercase())
        .filter(|prefix| !prefix.is_empty());
    UPSTREAMS
        .iter()
        .find(|upstream| prefix.as_deref() == Some(upstream.name))
        .or_else(|| {
            UPSTREAMS
                .iter()
                .find(|upstream| upstream.family.is_match(model_id))
        })
        .map(|upstream| upstream.name)
}

/// The one vendor a failure text names ("...access the Anthropic API"); `None` when it names none or several.
pub fn failure_upstream(error_message: &str) -> Option<&'static str> {
    let mut named = UPSTREAMS
        .iter()
        .filter(|upstream| upstream.named.is_match(error_message));
    match (named.next(), named.next()) {
        (Some(upstream), None) => Some(upstream.name),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{failure_upstream, model_upstream};

    #[test]
    fn names_the_vendor_behind_a_model_id() {
        assert_eq!(
            model_upstream("anthropic/claude-opus-5-5"),
            Some("anthropic")
        );
        assert_eq!(model_upstream("claude-sonnet-5"), Some("anthropic"));
        assert_eq!(model_upstream("gpt-6.1-sol"), Some("openai"));
        assert_eq!(model_upstream("o3-mini"), Some("openai"));
        assert_eq!(model_upstream("custom-deployment"), None);
    }

    #[test]
    fn names_the_one_vendor_a_failure_names() {
        assert_eq!(
            failure_upstream(
                "400 Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing."
            ),
            Some("anthropic")
        );
        assert_eq!(
            failure_upstream("400 Your credit balance is too low. Please go to Plans & Billing."),
            None
        );
        assert_eq!(failure_upstream("Anthropic or OpenAI refused"), None);
    }
}
