//! Port of senpi `packages/coding-agent/src/core/reply-language-request.ts` (omo#11527).

use regex::Regex;
use std::sync::LazyLock;

const REQUESTABLE_LANGUAGES: &[(&str, &[&str])] = &[
    ("English", &["영어"]),
    ("Korean", &["한국어", "한글"]),
    ("Japanese", &["일본어"]),
    ("Chinese", &["중국어"]),
    ("French", &["프랑스어", "불어"]),
    ("German", &["독일어"]),
    ("Spanish", &["스페인어"]),
    ("Russian", &["러시아어"]),
    ("Portuguese", &["포르투갈어"]),
    ("Italian", &["이탈리아어"]),
    ("Vietnamese", &["베트남어"]),
    ("Thai", &["태국어"]),
];

pub const REQUESTABLE_LANGUAGE_NAMES: &[&str] = &[
    "English",
    "Korean",
    "Japanese",
    "Chinese",
    "French",
    "German",
    "Spanish",
    "Russian",
    "Portuguese",
    "Italian",
    "Vietnamese",
    "Thai",
];

const MAX_REQUEST_CHARS: usize = 120;

const LEAD_WORDS: &str = "앞으로|이제|이제부터|지금부터|다음부터|그리고|그럼|그냥|혹시|제발|꼭|아니|아니다|아니요|아뇨|음|자|ok|okay|please|and|also|so|now|no|wait|actually|from now on";
const KOREAN_ENDING: &str = "(?:해|해줘|해 줘|해주세요|해 주세요|해줄래|해요|하세요|해라|하자|해주라|해주시겠어요|부탁해|부탁해요|부탁드려요|부탁합니다)";
const KOREAN_REPLY_NOUN: &str = "(?:답변|대답|응답|답장)";

fn korean_names_pattern() -> String {
    REQUESTABLE_LANGUAGES
        .iter()
        .flat_map(|(_, names)| names.iter().copied())
        .collect::<Vec<_>>()
        .join("|")
}

fn english_names_pattern() -> String {
    REQUESTABLE_LANGUAGE_NAMES.join("|")
}

static DIRECTIVES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let lead = format!("^(?:(?:{LEAD_WORDS})\\s*,?\\s*)*");
    let korean = korean_names_pattern();
    let english = english_names_pattern();
    let patterns = [
        format!(
            "{lead}{KOREAN_REPLY_NOUN}\\s*(?:은|는|도|을)?\\s*(?:앞으로|이제|전부|모두|다)?\\s*({korean})\\s*(?:으로|로)\\s*(?:만|좀)?\\s*{KOREAN_ENDING}$"
        ),
        format!(
            "{lead}({korean})\\s*(?:으로|로)\\s*(?:만|좀)?\\s*(?:답변|대답|응답|답장|답|말|얘기|이야기|소통)\\s*(?:을|좀)?\\s*{KOREAN_ENDING}$"
        ),
        format!(
            "{lead}(?:(?:can|could|would|will) you\\s+)?(?:please\\s+)?(?:reply|respond|answer|talk|speak|communicate|chat)(?:\\s+(?:to me|me|back))?\\s+(?:only\\s+)?in\\s+({english})(?:\\s*,?\\s*(?:from now on|please|only|going forward|for now|from here on))*$"
        ),
        format!(
            "{lead}(?:please\\s+)?use\\s+({english})\\s+(?:only\\s+)?(?:from now on|for (?:your |all )?(?:replies|responses|answers))(?:\\s*,?\\s*please)?$"
        ),
    ];
    patterns
        .into_iter()
        .enumerate()
        .map(|(index, pattern)| {
            let pattern = if index >= 2 {
                format!("(?i){pattern}")
            } else {
                pattern
            };
            Regex::new(&pattern).unwrap_or_else(|error| panic!("reply-language directive: {error}"))
        })
        .collect()
});

static REPORTED_CONTENT: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"[:：]\s*$",
        r"^\s*[^\s:：][^:：\n]{0,30}[:：]\s*\S",
        r"^\s*>",
        r#"["“‘<]"#,
        r"(?i)-{2,}\s*(?:forwarded|original)\b|\b(?:forwarded message|original message)\b|^\s*(?:from|sent|to|subject|date)\s*[:：]|전달된\s*메시지|원본\s*메시지|원문",
        r"(?i)\b(?:said|says|wrote|writes|asked|asks|told|tells|replied|commented|quoted|mentioned|mentions|according to)\b|라고|이라고|말했|말하길|말씀하셨|말씀하시길|요청하셨|그러시|썼|적었|했대|하래|하랬|달래|하더라|하네|그러더라|그랬|에\s*따르면",
        r"[—–]|(?:^|\s)-{1,2}\s*\p{L}",
    ]
    .into_iter()
    .map(|pattern| Regex::new(pattern).unwrap_or_else(|error| panic!("reported-content marker: {error}")))
    .collect()
});

fn without_fenced_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut inside = false;
    while let Some(open) = rest.find("```") {
        if !inside {
            out.push_str(&rest[..open]);
        }
        rest = &rest[open + 3..];
        inside = !inside;
    }
    if !inside {
        out.push_str(rest);
    }
    out
}

fn language_of(name: &str) -> Option<String> {
    for (language, names) in REQUESTABLE_LANGUAGES {
        if names.contains(&name) {
            return Some(language.to_string());
        }
    }
    REQUESTABLE_LANGUAGE_NAMES
        .iter()
        .find(|language| language.eq_ignore_ascii_case(name))
        .map(|language| language.to_string())
}

fn line_directive(line: &str) -> Option<String> {
    let mut requested: Option<String> = None;
    for sentence in line.split(['.', '!', '?', '。', '！', '？', '~']) {
        let trimmed = sentence.trim();
        if trimmed.is_empty() {
            continue;
        }
        for directive in DIRECTIVES.iter() {
            if let Some(captures) = directive.captures(trimmed)
                && let Some(name) = captures.get(1)
                && let Some(language) = language_of(name.as_str())
            {
                requested = Some(language);
            }
        }
    }
    requested
}

/// The reply language the user explicitly asks for, when the whole message is a one-line
/// directive of at most 120 characters and carries no mark of reported speech.
pub fn read_reply_language_request(text: &str) -> Option<String> {
    let cleaned = crate::user_language::strip_tagged_blocks_public(&without_fenced_code(text));
    let message = cleaned.trim();
    let mut lines = message.lines().filter(|line| !line.trim().is_empty());
    let line = lines.next()?;
    if lines.next().is_some() || line.trim().chars().count() > MAX_REQUEST_CHARS {
        return None;
    }
    if REPORTED_CONTENT.iter().any(|marker| marker.is_match(line)) {
        return None;
    }
    line_directive(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_explicit_one_line_directive_names_the_language() {
        assert_eq!(
            read_reply_language_request("영어로 답해줘").as_deref(),
            Some("English")
        );
        assert_eq!(
            read_reply_language_request("앞으로 답변은 영어로 해줘. 빌드 로그 확인해줘").as_deref(),
            Some("English"),
            "the directive sentence alone names the language; the rest of the message is ignored"
        );
        assert_eq!(
            read_reply_language_request("please reply in Korean from now on").as_deref(),
            Some("Korean")
        );
        assert_eq!(read_reply_language_request("빌드 로그 확인해줘"), None);
    }
}
