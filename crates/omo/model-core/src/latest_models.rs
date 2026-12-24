//! Current member of each family; aliases read this registry. Deliberate older rungs
//! (`claude-opus-4-6`, the Opus 5.5 rungs behind Opus 5.6, `gpt-5.6-sol`, `claude-fable-5-1`,
//! the GPT-6 / GPT-6.1 Sol rungs behind GPT-6.2 Sol, and the GPT-6.2 Astra rungs behind
//! GPT-6.3 Astra) stay literal.
//! `kimiK3` is the previous Kimi generation, kept for the rungs of providers that do not serve
//! `kimi` yet (OpenCode Zen, Bailian, Firmware, Ollama Cloud, AIHubMix).
pub const GPT_ASTRA: &str = "gpt-6.3-astra";
pub const CLAUDE_OPUS: &str = "claude-opus-5-6";
pub const CLAUDE_SONNET: &str = "claude-sonnet-5-5";
pub const CLAUDE_HAIKU: &str = "claude-haiku-5-5";
pub const LATEST_MODEL_BY_FAMILY: &[(&str, &str)] = &[
    ("claudeOpus", CLAUDE_OPUS),
    ("claudeSonnet", CLAUDE_SONNET),
    ("claudeHaiku", CLAUDE_HAIKU),
    ("claudeFable", "claude-fable-5-2"),
    ("gptAstra", GPT_ASTRA),
    ("gptSol", "gpt-6.2-sol"),
    ("gptSolFast", "gpt-6.2-sol-fast"),
    ("gptLunaFast", "gpt-6-luna-fast"),
    ("glm", "glm-5.3"),
    ("glmFlash", "glm-5.3-flash"),
    ("kimi", "kimi-k3.1-pro"),
    ("kimiK3", "kimi-k3"),
    ("geminiPro", "gemini-4-argon"),
];
