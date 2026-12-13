//! Port of interactive/risky-main-model-warning.ts (senpi#7295, row 257).

use maho_ai::types::Model;

pub const RISKY_MAIN_MODEL_WARNING: &str = "Not a recommended model. It can perform dangerous actions such as harming your computer and has not been tested. Please use a different model.";

/// Whether `X` hangs off a family name: a letter or digit before it, a letter or combining mark after, so a
/// family name cannot follow or precede one (senpi#2753).
fn is_attached(char: char) -> bool {
    char.is_alphabetic()
        || char.is_numeric()
        || (0x300..=0x36f).contains(&(char as u32))
        || (0x483..=0x489).contains(&(char as u32))
        || (0x591..=0x5bd).contains(&(char as u32))
        || (0x5bf..=0x5c2).contains(&(char as u32))
        || (0x5c4..=0x5c7).contains(&(char as u32))
        || (0x610..=0x61a).contains(&(char as u32))
        || (0x64b..=0x65f).contains(&(char as u32))
        || char == '\u{200c}'
        || char == '\u{200d}'
}

/// A family name at a word boundary in `label`, case-insensitively. A version suffix may still follow a family
/// name; a combining mark may not, because it carries the label's own accent.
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
            .is_none_or(|char| !char.is_alphabetic() && !(0x300..=0x36f).contains(&(char as u32)));
        before_ok && after_ok
    })
}

/// senpi `isRiskyMainModel`: the deliberately-risky main-model families (Qwen, MiniMax), matched on a word
/// boundary in the fields a user sees on the main-model surfaces. A version suffix may still follow.
pub fn is_risky_main_model(model: &Model) -> bool {
    let label = format!("{}/{} {}", model.provider, model.id, model.name);
    family_at_boundary(&label, "minimax")
        || family_at_boundary(&label, "minimaxai")
        || family_at_boundary(&label, "qwen")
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
