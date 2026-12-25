use model_core::CATEGORY_MODEL_REQUIREMENTS;
use pretty_assertions::assert_eq;

use crate::support::entry;

#[test]
fn deep_keeps_the_previous_astra_behind_the_latest_and_requires_one() {
    let requirement = &CATEGORY_MODEL_REQUIREMENTS["deep"];
    assert_eq!(
        requirement.fallback_chain,
        vec![
            entry(
                &["openai", "chatgpt-subscription", "opencode"],
                "gpt-6.3-astra",
                Some("medium")
            ),
            entry(
                &["openai", "chatgpt-subscription", "opencode"],
                "gpt-6.2-astra",
                Some("medium")
            ),
        ]
    );
    assert_eq!(requirement.requires_any_model, Some(true));
}

#[test]
fn visual_engineering_starts_with_fable_5_2_max() {
    assert_eq!(
        CATEGORY_MODEL_REQUIREMENTS["visual-engineering"]
            .fallback_chain
            .first(),
        Some(&entry(
            &["anthropic", "anthropic-api", "github-copilot", "opencode"],
            "claude-fable-5-2",
            Some("max")
        ))
    );
}

#[test]
fn visual_engineering_follows_the_approved_6_rung_chain() {
    assert_eq!(
        CATEGORY_MODEL_REQUIREMENTS["visual-engineering"].fallback_chain,
        vec![
            entry(
                &["anthropic", "anthropic-api", "github-copilot", "opencode"],
                "claude-fable-5-2",
                Some("max")
            ),
            entry(
                &["anthropic", "anthropic-api", "github-copilot", "opencode"],
                "claude-fable-5-1",
                Some("max")
            ),
            entry(
                &["anthropic", "anthropic-api", "github-copilot", "opencode"],
                "claude-opus-5-6",
                Some("max")
            ),
            entry(
                &["anthropic", "anthropic-api", "github-copilot", "opencode"],
                "claude-opus-5-5",
                Some("max")
            ),
            entry(
                &["kimi-for-coding", "moonshotai", "opencode-go"],
                "kimi-k3.1-pro",
                Some("max")
            ),
            entry(&["opencode"], "kimi-k3", Some("max")),
        ]
    );
}

#[test]
fn quick_follows_the_approved_9_rung_chain() {
    assert_eq!(
        CATEGORY_MODEL_REQUIREMENTS["quick"].fallback_chain,
        vec![
            entry(
                &["openai", "chatgpt-subscription"],
                "gpt-6-luna-fast",
                Some("low")
            ),
            entry(
                &["anthropic", "anthropic-api", "github-copilot"],
                "claude-haiku-5-5",
                Some("medium")
            ),
            entry(&["deepseek"], "deepseek-flash", Some("off")),
            entry(
                &[
                    "qwen-token-plan",
                    "alibaba-token-plan",
                    "bailian-coding-plan"
                ],
                "qwen3.6-flash",
                Some("low")
            ),
            entry(&["opencode-go"], "minimax-m3", Some("max")),
            entry(&["opencode-go"], "minimax-m2.7", Some("max")),
            entry(&["xai"], "grok-4.20-0309-non-reasoning", None),
            entry(&["zai-coding-plan"], "glm-5.3-flash", Some("low")),
            entry(&["xiaomi"], "mimo-v2.6-flash", Some("low")),
        ]
    );
}

#[test]
fn unspecified_low_follows_the_approved_11_rung_chain_headed_by_claude_sonnet_5_5_medium() {
    assert_eq!(
        CATEGORY_MODEL_REQUIREMENTS["unspecified-low"].fallback_chain,
        vec![
            entry(
                &["anthropic", "anthropic-api", "github-copilot", "opencode"],
                "claude-sonnet-5-5",
                Some("medium")
            ),
            entry(&["xiaomi", "opencode-go"], "mimo-v2.6-pro", Some("max")),
            entry(
                &["xai", "github-copilot", "opencode-go"],
                "grok-4.7",
                Some("xhigh")
            ),
            entry(&["zai-coding-plan", "opencode-go"], "glm-5.3", Some("high")),
            entry(
                &["openai", "chatgpt-subscription"],
                "gpt-6.2-sol",
                Some("medium")
            ),
            entry(
                &["openai", "chatgpt-subscription"],
                "gpt-6.1-sol",
                Some("medium")
            ),
            entry(
                &[
                    "openai",
                    "chatgpt-subscription",
                    "github-copilot",
                    "opencode"
                ],
                "gpt-5.6-sol",
                Some("medium")
            ),
            entry(
                &["anthropic", "anthropic-api", "github-copilot", "opencode"],
                "claude-sonnet-5",
                Some("low")
            ),
            entry(
                &[
                    "qwen-token-plan",
                    "alibaba-token-plan",
                    "qwen-token-plan-cn",
                    "alibaba-token-plan-cn"
                ],
                "qwen3.8-max-preview",
                Some("max")
            ),
            entry(&["deepseek", "opencode-go"], "deepseek-v4-pro", Some("max")),
            entry(&["xiaomi", "opencode-go"], "mimo-v2.5-pro", Some("max")),
        ]
    );
}

#[test]
fn unspecified_high_follows_the_approved_opus_first_chain() {
    assert_eq!(
        CATEGORY_MODEL_REQUIREMENTS["unspecified-high"].fallback_chain,
        vec![
            entry(
                &["anthropic", "anthropic-api", "github-copilot", "opencode"],
                "claude-opus-5-6",
                Some("medium")
            ),
            entry(
                &["anthropic", "anthropic-api", "github-copilot", "opencode"],
                "claude-opus-5-5",
                Some("medium")
            ),
            entry(&["zai-coding-plan", "opencode-go"], "glm-5.3", Some("max")),
            entry(
                &["kimi-for-coding", "moonshotai", "opencode-go"],
                "kimi-k3.1-pro",
                Some("max")
            ),
            entry(&["opencode"], "kimi-k3", Some("max")),
        ]
    );
}

#[test]
fn deep_and_visual_engineering_no_longer_hard_require_primary_models() {
    for category in ["deep", "visual-engineering"] {
        assert_eq!(
            CATEGORY_MODEL_REQUIREMENTS[category].requires_model, None,
            "{category}"
        );
    }
}
