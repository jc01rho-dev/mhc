//! Port of senpi `packages/coding-agent/src/core/reply-language-reading.ts`.
//!
//! The language a user message is written in (omo#11527), read from the user's own lines only
//! (`own_lines`): code, tagged blocks, links, quoted spans and lines, and pasted log or error
//! lines do not count.

use crate::user_prose::{ProseScan, own_lines};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplyLanguageReading {
    None,
    Latin,
    Language(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScriptName {
    Hangul,
    Kana,
    Han,
    Thai,
    Greek,
    Hebrew,
    Cyrillic,
    Arabic,
    Devanagari,
}

fn script_of(ch: char) -> Option<ScriptName> {
    let cp = ch as u32;
    if (0x1100..=0x11FF).contains(&cp)
        || (0x302E..=0x302F).contains(&cp)
        || (0x3130..=0x318F).contains(&cp)
        || (0xA960..=0xA97F).contains(&cp)
        || (0xAC00..=0xD7A3).contains(&cp)
        || (0xD7B0..=0xD7FF).contains(&cp)
        || (0xFFA0..=0xFFDC).contains(&cp)
    {
        return Some(ScriptName::Hangul);
    }
    if (0x3040..=0x309F).contains(&cp)
        || (0x30A0..=0x30FF).contains(&cp)
        || (0x31F0..=0x31FF).contains(&cp)
        || (0xFF66..=0xFF9D).contains(&cp)
    {
        return Some(ScriptName::Kana);
    }
    if (0x3400..=0x4DBF).contains(&cp)
        || (0x4E00..=0x9FFF).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0x20000..=0x2A6DF).contains(&cp)
        || (0x2A700..=0x2B73F).contains(&cp)
        || (0x2B740..=0x2B81F).contains(&cp)
        || (0x2B820..=0x2CEAF).contains(&cp)
        || (0x2CEB0..=0x2EBEF).contains(&cp)
        || (0x30000..=0x3134F).contains(&cp)
    {
        return Some(ScriptName::Han);
    }
    if (0x0E00..=0x0E7F).contains(&cp) {
        return Some(ScriptName::Thai);
    }
    if (0x0370..=0x03FF).contains(&cp) || (0x1F00..=0x1FFF).contains(&cp) {
        return Some(ScriptName::Greek);
    }
    if (0x0590..=0x05FF).contains(&cp) || (0xFB1D..=0xFB4F).contains(&cp) {
        return Some(ScriptName::Hebrew);
    }
    if (0x0400..=0x04FF).contains(&cp)
        || (0x0500..=0x052F).contains(&cp)
        || (0x2DE0..=0x2DFF).contains(&cp)
        || (0xA640..=0xA69F).contains(&cp)
        || (0x1C80..=0x1C8F).contains(&cp)
    {
        return Some(ScriptName::Cyrillic);
    }
    if (0x0600..=0x06FF).contains(&cp)
        || (0x0750..=0x077F).contains(&cp)
        || (0x08A0..=0x08FF).contains(&cp)
        || (0xFB50..=0xFDFF).contains(&cp)
        || (0xFE70..=0xFEFF).contains(&cp)
    {
        return Some(ScriptName::Arabic);
    }
    if (0x0900..=0x097F).contains(&cp) || (0xA8E0..=0xA8FF).contains(&cp) {
        return Some(ScriptName::Devanagari);
    }
    None
}

/// A script shared by several languages is named by its script, never by a guessed language.
fn language_of_script(script: ScriptName) -> Option<&'static str> {
    match script {
        ScriptName::Hangul => Some("Korean"),
        ScriptName::Kana => Some("Japanese"),
        ScriptName::Thai => Some("Thai"),
        ScriptName::Greek => Some("Greek"),
        ScriptName::Hebrew => Some("Hebrew"),
        ScriptName::Cyrillic => Some("Cyrillic script"),
        ScriptName::Arabic => Some("Arabic script"),
        ScriptName::Devanagari => Some("Devanagari script"),
        ScriptName::Han => None,
    }
}

/// Every language name a reading can carry; a note never carries any other text.
pub const SCRIPT_LANGUAGE_NAMES: [&str; 9] = [
    "Korean",
    "Japanese",
    "Thai",
    "Greek",
    "Hebrew",
    "Cyrillic script",
    "Arabic script",
    "Devanagari script",
    "Chinese",
];

/// A script that is at least this share of the words decides the language.
const SCRIPT_SHARE: f64 = 0.3;

/// Characters per word for scripts written without spaces (Chinese, Japanese, Thai).
const UNSPACED_CHARS_PER_WORD: f64 = 2.0;

/// senpi `SCRIPTS`: a word is read by the first script in this order it contains.
const SCRIPT_ORDER: [ScriptName; 9] = [
    ScriptName::Hangul,
    ScriptName::Kana,
    ScriptName::Han,
    ScriptName::Thai,
    ScriptName::Greek,
    ScriptName::Hebrew,
    ScriptName::Cyrillic,
    ScriptName::Arabic,
    ScriptName::Devanagari,
];

fn is_spaced(script: ScriptName) -> bool {
    matches!(
        script,
        ScriptName::Hangul
            | ScriptName::Greek
            | ScriptName::Hebrew
            | ScriptName::Cyrillic
            | ScriptName::Arabic
            | ScriptName::Devanagari
    )
}

/// senpi `\p{Script=Latin}`: the Latin script blocks, a word with no other script in them, plus
/// the combining marks a Latin word may carry.
fn is_latin(ch: char) -> bool {
    let cp = ch as u32;
    (0x0041..=0x005A).contains(&cp)
        || (0x0061..=0x007A).contains(&cp)
        || (0x00AA..=0x00AA).contains(&cp)
        || (0x00BA..=0x00BA).contains(&cp)
        || (0x00C0..=0x00D6).contains(&cp)
        || (0x00D8..=0x00F6).contains(&cp)
        || (0x00F8..=0x02FF).contains(&cp)
        || (0x1E00..=0x1EFF).contains(&cp)
        || (0x2C60..=0x2C7F).contains(&cp)
        || (0xA720..=0xA7FF).contains(&cp)
        || (0xAB30..=0xAB6F).contains(&cp)
        || (0xFF21..=0xFF3A).contains(&cp)
        || (0xFF41..=0xFF5A).contains(&cp)
}

fn lettered(word: &str) -> bool {
    word.chars().any(|ch| ch.is_alphabetic())
}

fn read_words(text: &str) -> ReplyLanguageReading {
    // In first-seen order, like the senpi `Map`, so a tie resolves the same way every time.
    let mut weights: Vec<(ScriptName, f64)> = Vec::new();
    let mut latin_words = 0.0f64;
    for word in text.split_whitespace() {
        match SCRIPT_ORDER.iter().find_map(|script| {
            let count = word
                .chars()
                .filter(|ch| script_of(*ch) == Some(*script))
                .count();
            (count > 0).then_some((*script, count))
        }) {
            Some((script, count)) => {
                let weight = if is_spaced(script) {
                    1.0
                } else {
                    count as f64 / UNSPACED_CHARS_PER_WORD
                };
                match weights.iter_mut().find(|(seen, _)| *seen == script) {
                    Some((_, value)) => *value += weight,
                    None => weights.push((script, weight)),
                }
            }
            None if word.chars().any(is_latin) => latin_words += 1.0,
            None => {}
        }
    }
    // Japanese mixes kana with Han characters; Han without kana is Chinese.
    let kana = weights
        .iter()
        .position(|(script, _)| *script == ScriptName::Kana);
    let han = weights
        .iter()
        .position(|(script, _)| *script == ScriptName::Han);
    if let (Some(kana), Some(han)) = (kana, han) {
        weights[kana].1 += weights[han].1;
        weights.remove(han);
    }
    let mut best: Option<(ScriptName, f64)> = None;
    let mut total = latin_words;
    for (script, weight) in &weights {
        total += weight;
        if best.is_none_or(|(_, best_weight)| *weight > best_weight) {
            best = Some((*script, *weight));
        }
    }
    if total == 0.0 {
        return ReplyLanguageReading::None;
    }
    let Some((best_script, best_weight)) = best else {
        return ReplyLanguageReading::Latin;
    };
    if best_weight < total * SCRIPT_SHARE {
        return ReplyLanguageReading::Latin;
    }
    let language = match language_of_script(best_script) {
        Some(name) => name,
        None => "Chinese",
    };
    ReplyLanguageReading::Language(language.to_owned())
}

/// The language of the user's own words. The first line with at least two words decides, since a
/// pasted block usually follows the user's request; without such a line, all of the prose decides.
pub fn read_reply_language(text: &str) -> ReplyLanguageReading {
    let mut scan = ProseScan::default();
    let lines = own_lines(text, &mut scan);
    let first = lines.iter().find(|line| {
        line.split_whitespace()
            .filter(|word| lettered(word))
            .count()
            >= 2
    });
    match first {
        Some(line) => read_words(line),
        None => read_words(&lines.join(" ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn korean() -> ReplyLanguageReading {
        ReplyLanguageReading::Language("Korean".to_owned())
    }

    fn latin() -> ReplyLanguageReading {
        ReplyLanguageReading::Latin
    }

    #[test]
    fn reads_the_upstream_language_cases() {
        for (text, expected) in [
            ("아직이야? 얼마나 진행됐어", korean()),
            ("PR #123 리뷰해줘 bundle-inputs check도 돌려", korean()),
            ("PR #4540\n리뷰해줘", korean()),
            (
                "<environment_context>\n  <cwd>/repo</cwd>\n</environment_context>\n고쳐줘",
                korean(),
            ),
            (
                "이거 봐줘\nThe build failed because the lease file was not flushed before replay started.",
                korean(),
            ),
            (
                "Error: ENOENT no such file\n    at open (fs.js:1:1)\n이거 왜 나?",
                korean(),
            ),
            (
                "why does this fail?\n파일을 찾을 수 없습니다. 경로를 다시 확인하세요.",
                latin(),
            ),
            (
                "why does this fail?\n오류: 파일을 찾을 수 없습니다",
                latin(),
            ),
            (
                "can you check this?\n> 빌드가 실패했습니다 다시 시도해 주세요",
                latin(),
            ),
            (
                "what does \"빌드가 실패했습니다 다시 시도\" mean here?",
                latin(),
            ),
            (
                "what does “빌드가 실패했습니다 다시 시도” mean here?",
                latin(),
            ),
            (
                "what does 「빌드가 실패했습니다 다시 시도」 mean here?",
                latin(),
            ),
            ("빌드가 실패했습니다 다시 시도해줘", korean()),
            ("\"build failed\" 이게 무슨 뜻이야?", korean()),
            (
                "please translate 안녕 into English for the greeting screen",
                latin(),
            ),
            ("corrige ce test s'il te plaît", latin()),
            (
                "このテストを直してください",
                ReplyLanguageReading::Language("Japanese".to_owned()),
            ),
            (
                "帮我看一下这个测试为什么失败",
                ReplyLanguageReading::Language("Chinese".to_owned()),
            ),
            (
                "Почини этот тест, пожалуйста",
                ReplyLanguageReading::Language("Cyrillic script".to_owned()),
            ),
            ("```\n빌드 실패\n```", ReplyLanguageReading::None),
            (
                "`빌드 실패` https://example.com/한국어",
                ReplyLanguageReading::None,
            ),
        ] {
            assert_eq!(read_reply_language(text), expected, "{text:?}");
        }
    }
}
