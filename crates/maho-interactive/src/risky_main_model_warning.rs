//! Port of interactive/risky-main-model-warning.ts (senpi#7295, row 257).

use maho_ai::types::Model;

pub const RISKY_MAIN_MODEL_WARNING: &str = "Not a recommended model. It can perform dangerous actions such as harming your computer and has not been tested. Please use a different model.";

/// A Unicode combining mark (Mn/Mc/Me, the Mark general categories) that attaches to a family name the way an
/// accent does, so it must not be treated as a word boundary (senpi#2753). Covers the common nonspacing mark
/// ranges consistently on both sides of the match.
fn is_combining_mark(char: char) -> bool {
    matches!(
        char as u32,
        0x0300..=0x036f
            | 0x0483..=0x0489
            | 0x0591..=0x05bd
            | 0x05bf
            | 0x05c1..=0x05c2
            | 0x05c4..=0x05c7
            | 0x0610..=0x061a
            | 0x064b..=0x065f
            | 0x0670
            | 0x06d6..=0x06dc
            | 0x06df..=0x06e4
            | 0x06e7..=0x06e8
            | 0x06ea..=0x06ed
            | 0x0711
            | 0x0730..=0x074a
            | 0x07a6..=0x07b0
            | 0x07eb..=0x07f3
            | 0x0816..=0x0819
            | 0x081b..=0x0823
            | 0x0825..=0x0827
            | 0x0829..=0x082d
            | 0x0859..=0x085b
            | 0x0898..=0x089f
            | 0x1ab0..=0x1ace
            | 0x1dc0..=0x1dff
            | 0x20d0..=0x20f0
            | 0xfe20..=0xfe2f
    ) || char == '\u{200c}'
        || char == '\u{200d}'
}

/// Whether `char` hangs off a family name: a letter or digit before it, or a combining mark / joiner on either
/// side, so a family name cannot follow or precede one (senpi#2753).
fn is_attached(char: char) -> bool {
    char.is_alphabetic() || char.is_numeric() || is_combining_mark(char)
}

/// A family name at a word boundary in `label`, case-insensitively. A version suffix (digit) may still follow a
/// family name; a letter or a combining mark may not, because it carries the label's own word/accent.
fn family_at_boundary(label: &str, family: &str) -> bool {
    let lowered = label.to_lowercase();
    let mut starts: Vec<usize> = Vec::new();
    let mut from = 0;
    while let Some(index) = lowered[from..].find(family) {
        starts.push(from + index);
        from += index + family.len();
    }
    starts.into_iter().any(|start| {
        let before_ok = lowered[..start]
            .chars()
            .next_back()
            .is_none_or(|char| !is_attached(char));
        let after = &lowered[start + family.len()..];
        let after_ok = after
            .chars()
            .next()
            .is_none_or(|char| !char.is_alphabetic() && !is_combining_mark(char));
        before_ok && after_ok
    })
}

/// senpi `isRiskyMainModel`: the deliberately-risky main-model families (Qwen, MiniMax), matched on a word
/// boundary in the fields a user sees on the main-model surfaces. A version suffix may still follow.
pub fn is_risky_main_model(model: &Model) -> bool {
    let label = format!("{}/{} {}", model.provider, model.id, model.name);
    // `minimaxi` (the provider id) is the minimax family name plus a trailing `i` that the plain
    // `minimax` boundary would reject; list it so the real provider is flagged.
    family_at_boundary(&label, "minimax")
        || family_at_boundary(&label, "minimaxai")
        || family_at_boundary(&label, "minimaxi")
        || family_at_boundary(&label, "qwen")
        // Real Qwen-family model ids that embed `qwen` inside a larger camel-cased token.
        || family_at_boundary(&label, "codeqwen")
        || family_at_boundary(&label, "qwenlong")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(provider: &str, id: &str, name: &str) -> Model {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "name": name,
            "api": "openai-responses",
            "provider": provider,
            "baseUrl": "",
            "reasoning": false,
            "input": ["text"],
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            "contextWindow": 100000,
            "maxTokens": 1000
        }))
        .expect("model")
    }

    /// senpi test/risky-main-model-warning-tui.test.ts: family names as their own word match, case aside.
    #[test]
    fn family_names_match_as_words() {
        for (provider, id, name) in [
            ("safe-provider", "QwEn3-Coder", "Safe Model"),
            ("MiniMax", "safe-model", "Safe Model"),
        ] {
            assert!(
                is_risky_main_model(&model(provider, id, name)),
                "{provider}/{id} {name}"
            );
        }
        assert!(is_risky_main_model(&model(
            "safe-provider",
            "safe-model",
            "Hosted MINIMAX M2"
        )));
        assert!(is_risky_main_model(&model(
            "strata",
            "qwen3.8-flash-next-coder-iq1_m",
            "Safe Model"
        )));
        assert!(is_risky_main_model(&model(
            "safe-provider",
            "MiniMaxAI/custom-checkpoint",
            "Safe Model"
        )));
        assert!(is_risky_main_model(&model(
            "safe-provider",
            "mini-max",
            "MiniMax M2"
        )));
        assert!(is_risky_main_model(&model(
            "safe-provider",
            "QWEN3-CODER",
            "Qwen 3 Coder"
        )));
        // Real provider/model ids that the word-boundary check must not miss (row 257 review).
        assert!(is_risky_main_model(&model(
            "minimaxi",
            "MiniMax-M2.5",
            "MiniMax M2.5"
        )));
        assert!(is_risky_main_model(&model(
            "safe-provider",
            "CodeQwen1.5-7B-Chat",
            "CodeQwen 1.5"
        )));
        assert!(is_risky_main_model(&model(
            "Tongyi-Zhiwen",
            "QwenLong-L1-32B",
            "QwenLong L1 32B"
        )));
        // A normal model matches nothing.
        assert!(!is_risky_main_model(&model(
            "openai",
            "gpt-5.6-sol",
            "GPT 5.6 Sol"
        )));
    }

    /// senpi#2753: a family name inside a larger word, or carrying a decomposed accent, is not the family.
    #[test]
    fn names_inside_larger_words_do_not_match() {
        for (provider, id, name) in [
            ("safe-provider", "acqwenetwork", "Safe Model"),
            ("notminimaximal", "safe-model", "Safe Model"),
            ("safe-provider", "safe-model", "Qwench Analytics"),
            ("safe-provider", "safe-model", "\u{c9}qwen Studio"),
            ("safe-provider", "safe-model", "E\u{301}qwen Studio"),
            ("safe-provider", "qwen\u{e4}-labs", "Safe Model"),
            ("safe-provider", "qwena\u{308}-labs", "Safe Model"),
            ("\u{434}minimax", "safe-model", "Safe Model"),
            ("safe-provider", "safe-model", "Qwen\u{301}"),
        ] {
            assert!(
                !is_risky_main_model(&model(provider, id, name)),
                "{provider}/{id} {name}"
            );
        }
    }
}
