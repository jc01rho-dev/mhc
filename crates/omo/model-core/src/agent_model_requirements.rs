//! Hardcoded agent fallback chains, copied value-for-value from the TypeScript tables.

use std::sync::LazyLock;

use indexmap::IndexMap;

use crate::model_requirement_types::FallbackEntry;
use crate::model_requirement_types::ModelRequirement;

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

fn entry(providers: &[&str], model: &str, variant: Option<&str>) -> FallbackEntry {
    FallbackEntry {
        providers: strings(providers),
        model: model.to_string(),
        variant: variant.map(str::to_string),
        ..FallbackEntry::default()
    }
}

/// Agent name -> requirement, in declaration order.
pub static AGENT_MODEL_REQUIREMENTS: LazyLock<IndexMap<&'static str, ModelRequirement>> =
    LazyLock::new(|| {
        IndexMap::from([
            (
                "sisyphus",
                ModelRequirement {
                    fallback_chain: vec![
                        entry(
                            &["anthropic", "github-copilot", "opencode"],
                            "claude-opus-5-6",
                            Some("max"),
                        ),
                        entry(
                            &["anthropic", "github-copilot", "opencode"],
                            "claude-opus-5-5",
                            Some("max"),
                        ),
                        entry(
                            &[
                                "opencode-go",
                                "kimi-for-coding",
                                "moonshotai",
                                "moonshotai-cn",
                            ],
                            "kimi-k3.1-pro",
                            None,
                        ),
                        entry(
                            &[
                                "opencode",
                                "bailian-coding-plan",
                                "firmware",
                                "ollama-cloud",
                                "aihubmix",
                            ],
                            "kimi-k3",
                            None,
                        ),
                        entry(
                            &[
                                "openai",
                                "chatgpt-subscription",
                                "github-copilot",
                                "opencode",
                            ],
                            "gpt-5.6-sol",
                            Some("medium"),
                        ),
                        entry(
                            &["zai-coding-plan", "opencode", "bailian-coding-plan"],
                            "glm-5.2",
                            None,
                        ),
                        entry(&["opencode"], "big-pickle", None),
                    ],
                    requires_any_model: Some(true),
                    ..ModelRequirement::default()
                },
            ),
            (
                "hephaestus",
                ModelRequirement {
                    fallback_chain: vec![
                        entry(
                            &[
                                "openai",
                                "chatgpt-subscription",
                                "github-copilot",
                                "opencode",
                            ],
                            "gpt-6-sol",
                            Some("medium"),
                        ),
                        entry(
                            &[
                                "openai",
                                "chatgpt-subscription",
                                "github-copilot",
                                "opencode",
                            ],
                            "gpt-5.6-sol",
                            Some("medium"),
                        ),
                    ],
                    requires_provider: Some(strings(&[
                        "openai",
                        "chatgpt-subscription",
                        "github-copilot",
                        "opencode",
                    ])),
                    requires_any_model: Some(true),
                    ..ModelRequirement::default()
                },
            ),
            (
                "oracle",
                ModelRequirement {
                    fallback_chain: vec![
                        entry(
                            &["openai", "chatgpt-subscription", "opencode"],
                            "gpt-5.6-sol",
                            Some("xhigh"),
                        ),
                        entry(&["github-copilot"], "gpt-5.6-sol", Some("high")),
                        entry(
                            &["google", "google-vertex", "opencode"],
                            "gemini-4-argon",
                            Some("high"),
                        ),
                        entry(
                            &["google", "github-copilot", "opencode"],
                            "gemini-3.1-pro",
                            Some("high"),
                        ),
                        entry(
                            &["anthropic", "github-copilot", "opencode"],
                            "claude-opus-5-6",
                            Some("max"),
                        ),
                        entry(
                            &["anthropic", "github-copilot", "opencode"],
                            "claude-opus-5-5",
                            Some("max"),
                        ),
                        entry(&["opencode-go"], "glm-5.2", None),
                    ],
                    ..ModelRequirement::default()
                },
            ),
            (
                "librarian",
                ModelRequirement {
                    fallback_chain: vec![
                        entry(
                            &["kimi-for-coding"],
                            "kimi-for-coding-highspeed",
                            Some("off"),
                        ),
                        entry(
                            &["openai", "chatgpt-subscription"],
                            "gpt-6-luna-fast",
                            Some("low"),
                        ),
                        entry(
                            &["anthropic", "github-copilot"],
                            "claude-haiku-5-5",
                            Some("medium"),
                        ),
                        entry(&["deepseek"], "deepseek-flash", Some("max")),
                        entry(
                            &["opencode-go", "bailian-coding-plan"],
                            "qwen3.7-plus",
                            None,
                        ),
                        entry(&["opencode-go"], "minimax-m2.7", None),
                    ],
                    ..ModelRequirement::default()
                },
            ),
            (
                "explore",
                ModelRequirement {
                    fallback_chain: vec![
                        entry(
                            &["kimi-for-coding"],
                            "kimi-for-coding-highspeed",
                            Some("off"),
                        ),
                        entry(
                            &["openai", "chatgpt-subscription"],
                            "gpt-6-luna-fast",
                            Some("low"),
                        ),
                        entry(
                            &["anthropic", "github-copilot"],
                            "claude-haiku-5-5",
                            Some("medium"),
                        ),
                        entry(&["deepseek"], "deepseek-flash", Some("max")),
                        entry(
                            &["opencode-go", "bailian-coding-plan"],
                            "qwen3.7-plus",
                            None,
                        ),
                        entry(&["opencode-go"], "minimax-m2.7", None),
                    ],
                    ..ModelRequirement::default()
                },
            ),
            (
                "multimodal-looker",
                ModelRequirement {
                    fallback_chain: vec![
                        entry(
                            &["openai", "chatgpt-subscription", "opencode"],
                            "gpt-5.6-sol",
                            Some("low"),
                        ),
                        entry(&["opencode-go"], "kimi-k3.1-pro", None),
                        entry(&["zai-coding-plan"], "glm-4.6v", None),
                        entry(
                            &[
                                "openai",
                                "chatgpt-subscription",
                                "github-copilot",
                                "opencode",
                            ],
                            "gpt-6-luna",
                            None,
                        ),
                    ],
                    ..ModelRequirement::default()
                },
            ),
            (
                "prometheus",
                ModelRequirement {
                    fallback_chain: vec![
                        entry(
                            &["anthropic", "github-copilot", "opencode"],
                            "claude-fable-5-2",
                            Some("xhigh"),
                        ),
                        entry(
                            &["anthropic", "github-copilot", "opencode"],
                            "claude-fable-5-1",
                            Some("xhigh"),
                        ),
                        entry(
                            &["anthropic", "github-copilot", "opencode"],
                            "claude-opus-5-6",
                            Some("max"),
                        ),
                        entry(
                            &["anthropic", "github-copilot", "opencode"],
                            "claude-opus-5-5",
                            Some("max"),
                        ),
                        entry(
                            &["opencode-go", "kimi-for-coding", "moonshotai"],
                            "kimi-k3.1-pro",
                            Some("max"),
                        ),
                        entry(&["opencode"], "kimi-k3", Some("max")),
                    ],
                    ..ModelRequirement::default()
                },
            ),
            (
                "metis",
                ModelRequirement {
                    fallback_chain: vec![
                        entry(
                            &["anthropic", "github-copilot", "opencode"],
                            "claude-fable-5-2",
                            Some("max"),
                        ),
                        entry(
                            &["anthropic", "github-copilot", "opencode"],
                            "claude-fable-5-1",
                            Some("max"),
                        ),
                        entry(
                            &["anthropic", "github-copilot", "opencode"],
                            "claude-opus-5-6",
                            Some("max"),
                        ),
                        entry(
                            &["anthropic", "github-copilot", "opencode"],
                            "claude-opus-5-5",
                            Some("max"),
                        ),
                        entry(
                            &["opencode-go", "kimi-for-coding", "moonshotai"],
                            "kimi-k3.1-pro",
                            Some("max"),
                        ),
                        entry(&["opencode"], "kimi-k3", Some("max")),
                    ],
                    ..ModelRequirement::default()
                },
            ),
            (
                "momus",
                ModelRequirement {
                    fallback_chain: vec![
                        entry(
                            &["openai", "chatgpt-subscription"],
                            "gpt-6.3-astra",
                            Some("xhigh"),
                        ),
                        entry(
                            &["openai", "chatgpt-subscription"],
                            "gpt-6.2-astra",
                            Some("xhigh"),
                        ),
                        entry(
                            &["openai", "chatgpt-subscription", "opencode"],
                            "gpt-6.3-astra",
                            Some("high"),
                        ),
                        entry(
                            &["openai", "chatgpt-subscription", "opencode"],
                            "gpt-6.2-astra",
                            Some("high"),
                        ),
                        entry(
                            &["anthropic", "github-copilot", "opencode"],
                            "claude-opus-5-6",
                            Some("max"),
                        ),
                        entry(
                            &["anthropic", "github-copilot", "opencode"],
                            "claude-opus-5-5",
                            Some("max"),
                        ),
                        entry(
                            &["google", "google-vertex", "opencode"],
                            "gemini-4-argon",
                            Some("high"),
                        ),
                        entry(
                            &["google", "github-copilot", "opencode"],
                            "gemini-3.1-pro",
                            Some("high"),
                        ),
                        entry(&["opencode-go"], "glm-5.2", None),
                    ],
                    ..ModelRequirement::default()
                },
            ),
            (
                "atlas",
                ModelRequirement {
                    fallback_chain: vec![
                        entry(
                            &["anthropic", "github-copilot", "opencode"],
                            "claude-sonnet-5",
                            None,
                        ),
                        entry(&["opencode-go"], "kimi-k3.1-pro", None),
                        entry(
                            &[
                                "openai",
                                "chatgpt-subscription",
                                "github-copilot",
                                "opencode",
                            ],
                            "gpt-5.6-sol",
                            Some("medium"),
                        ),
                        entry(&["opencode-go"], "minimax-m3", None),
                        entry(
                            &["minimax-coding-plan", "minimax-cn-coding-plan"],
                            "MiniMax-M3",
                            None,
                        ),
                        entry(&["opencode-go"], "minimax-m2.7", None),
                    ],
                    ..ModelRequirement::default()
                },
            ),
            (
                "sisyphus-junior",
                ModelRequirement {
                    fallback_chain: vec![
                        entry(
                            &["anthropic", "github-copilot", "opencode"],
                            "claude-sonnet-5",
                            None,
                        ),
                        entry(&["opencode-go"], "kimi-k3.1-pro", None),
                        entry(
                            &[
                                "openai",
                                "chatgpt-subscription",
                                "github-copilot",
                                "opencode",
                            ],
                            "gpt-5.6-sol",
                            Some("medium"),
                        ),
                        entry(&["opencode-go"], "minimax-m3", None),
                        entry(
                            &["minimax-coding-plan", "minimax-cn-coding-plan"],
                            "MiniMax-M3",
                            None,
                        ),
                        entry(&["opencode-go"], "minimax-m2.7", None),
                        entry(&["opencode"], "big-pickle", None),
                    ],
                    ..ModelRequirement::default()
                },
            ),
        ])
    });

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argon_high_precedes_previous_pro_without_copilot() {
        // oracle keeps its fixed positions; momus lost its three GPT-6 Astra rungs
        // (omo a081fe1547), so its argon rung is found by position search instead of a
        // fixed index, and no momus rung may name gpt-6-astra any more.
        let oracle = &AGENT_MODEL_REQUIREMENTS["oracle"].fallback_chain;
        assert_eq!(
            oracle[2],
            entry(
                &["google", "google-vertex", "opencode"],
                "gemini-4-argon",
                Some("high")
            )
        );
        assert_eq!(
            oracle[3],
            entry(
                &["google", "github-copilot", "opencode"],
                "gemini-3.1-pro",
                Some("high")
            )
        );
        for agent in ["oracle", "momus"] {
            let chain = &AGENT_MODEL_REQUIREMENTS[agent].fallback_chain;
            let argon_at = chain
                .iter()
                .position(|rung| rung.model == "gemini-4-argon")
                .expect("argon rung");
            let pro_at = chain
                .iter()
                .position(|rung| rung.model == "gemini-3.1-pro")
                .expect("previous pro rung");
            assert!(
                argon_at < pro_at,
                "{agent}: argon must precede previous pro"
            );
            assert_eq!(
                chain[argon_at],
                entry(
                    &["google", "google-vertex", "opencode"],
                    "gemini-4-argon",
                    Some("high")
                ),
                "{agent}"
            );
            assert_eq!(
                chain[pro_at],
                entry(
                    &["google", "github-copilot", "opencode"],
                    "gemini-3.1-pro",
                    Some("high")
                ),
                "{agent}"
            );
        }
        assert!(
            AGENT_MODEL_REQUIREMENTS["momus"]
                .fallback_chain
                .iter()
                .all(|rung| rung.model != "gpt-6-astra"),
            "momus carries no GPT-6 Astra rung (omo a081fe1547)"
        );
        let argon: Vec<_> = AGENT_MODEL_REQUIREMENTS
            .values()
            .flat_map(|requirement| &requirement.fallback_chain)
            .filter(|rung| rung.model == "gemini-4-argon")
            .collect();
        assert_eq!(argon.len(), 2);
        for rung in argon {
            assert!(matches!(
                rung.variant.as_deref(),
                Some("low" | "medium" | "high")
            ));
            assert!(
                !rung
                    .providers
                    .iter()
                    .any(|provider| provider == "github-copilot")
            );
        }
    }

    #[test]
    fn fast_agents_use_haiku_medium_as_third_rung() {
        for agent in ["librarian", "explore"] {
            assert_eq!(
                AGENT_MODEL_REQUIREMENTS[agent].fallback_chain,
                vec![
                    entry(
                        &["kimi-for-coding"],
                        "kimi-for-coding-highspeed",
                        Some("off")
                    ),
                    entry(
                        &["openai", "chatgpt-subscription"],
                        "gpt-6-luna-fast",
                        Some("low")
                    ),
                    entry(
                        &["anthropic", "github-copilot"],
                        "claude-haiku-5-5",
                        Some("medium")
                    ),
                    entry(&["deepseek"], "deepseek-flash", Some("max")),
                    entry(
                        &["opencode-go", "bailian-coding-plan"],
                        "qwen3.7-plus",
                        None
                    ),
                    entry(&["opencode-go"], "minimax-m2.7", None),
                ]
            );
        }
    }
}
