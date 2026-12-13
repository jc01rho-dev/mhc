//! Port of senpi `packages/coding-agent/src/core/reply-language-request.ts`.
//!
//! An explicit reply-language request (omo#11527). A message has a request only when, after fenced
//! code and tagged blocks are removed, it is ONE non-empty line of at most 120 characters whose
//! sentence is the directive ("영어로 답해줘", "please reply in Korean from now on"), optionally
//! after a few lead words, and the line has no mark of reported speech: no quotation mark, speaker
//! prefix, dash attribution, header or attribution verb. Any message of several lines has no
//! request: four review rounds showed that pasted or reported content across lines cannot be told
//! apart by a list of markers, a wrong request is sticky (it outranks the user's language and
//! survives compaction), and a missed one only costs the note. A directive inside a longer message
//! is ignored by design.

use std::sync::LazyLock;

use regex::Regex;

use crate::user_prose::{ProseScan, has_quote_mark, without_tagged_blocks};

/// Languages a user can ask for by name, with their Korean names.
const REQUESTABLE_LANGUAGES: [(&str, &[&str]); 12] = [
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

/// Every language name a note can carry from a request.
pub const REQUESTABLE_LANGUAGE_NAMES: [&str; 12] = [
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

fn language_of(name: &str) -> Option<String> {
    for (language, names) in REQUESTABLE_LANGUAGES {
        if names.contains(&name) {
            return Some(language.to_owned());
        }
    }
    REQUESTABLE_LANGUAGE_NAMES
        .into_iter()
        .find(|language| language.eq_ignore_ascii_case(name))
        .map(str::to_owned)
}

const LEAD_WORDS: &str = "앞으로|이제|이제부터|지금부터|다음부터|그리고|그럼|그냥|혹시|제발|꼭|아니|아니다|아니요|아뇨|음|자|ok|okay|please|and|also|so|now|no|wait|actually|from now on";
const KOREAN_ENDING: &str = "(?:해|해줘|해 줘|해주세요|해 주세요|해줄래|해요|하세요|해라|하자|해주라|해주시겠어요|부탁해|부탁해요|부탁드려요|부탁합니다)";
const KOREAN_REPLY_NOUN: &str = "(?:답변|대답|응답|답장)";

/// Each pattern spans the whole sentence; group 1 is the language.
static DIRECTIVES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let lead = format!("^(?:(?:{LEAD_WORDS})\\s*,?\\s*)*");
    let korean_names = REQUESTABLE_LANGUAGES
        .iter()
        .flat_map(|(_, names)| names.iter().copied())
        .collect::<Vec<_>>()
        .join("|");
    let english_names = REQUESTABLE_LANGUAGE_NAMES.join("|");
    let patterns: [(String, bool); 4] = [
        (
            format!(
                "{lead}{KOREAN_REPLY_NOUN}\\s*(?:은|는|도|을)?\\s*(?:앞으로|이제|전부|모두|다)?\\s*({korean_names})\\s*(?:으로|로)\\s*(?:만|좀)?\\s*{KOREAN_ENDING}$"
            ),
            false,
        ),
        (
            format!(
                "{lead}({korean_names})\\s*(?:으로|로)\\s*(?:만|좀)?\\s*(?:답변|대답|응답|답장|답|말|얘기|이야기|소통)\\s*(?:을|좀)?\\s*{KOREAN_ENDING}$"
            ),
            false,
        ),
        (
            format!(
                "{lead}(?:(?:can|could|would|will) you\\s+)?(?:please\\s+)?(?:reply|respond|answer|talk|speak|communicate|chat)(?:\\s+(?:to me|me|back))?\\s+(?:only\\s+)?in\\s+({english_names})(?:\\s*,?\\s*(?:from now on|please|only|going forward|for now|from here on))*$"
            ),
            true,
        ),
        (
            format!(
                "{lead}(?:please\\s+)?use\\s+({english_names})\\s+(?:only\\s+)?(?:from now on|for (?:your |all )?(?:replies|responses|answers))(?:\\s*,?\\s*please)?$"
            ),
            true,
        ),
    ];
    patterns
        .into_iter()
        .map(|(pattern, case_insensitive)| {
            let pattern = if case_insensitive {
                format!("(?i){pattern}")
            } else {
                pattern
            };
            Regex::new(&pattern).unwrap_or_else(|error| panic!("reply-language directive: {error}"))
        })
        .collect()
});

/// A message with a request is one line of at most this many characters (UTF-16 code units).
const MAX_REQUEST_CHARS: usize = 120;

/// Anything that marks reported speech; one match means the line is not the user's own directive.
/// senpi's `\w` and `\b` are ASCII, so the classes spell the ASCII sets out. Each probe is checked
/// against the line itself, never against a multi-line capture.
static REPORTED_CONTENT: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"[:：]\s*$",
        r"^\s*[^\s:：][^:：\n]{0,30}[:：]\s*\S",
        r"^\s*>",
        r"-{2,}\s*(?:forwarded|original)\b|[A-Za-z0-9_](?:forwarded message|original message)\b|^\s*(?:from|sent|to|subject|date)\s*[:：]|전달된\s*메시지|원본\s*메시지|원문",
        r"(?:said|says|wrote|writes|asked|asks|told|tells|replied|commented|quoted|mentioned|mentions|according to)\b|라고|이라고|말했|말하길|말씀하셨|말씀하시길|요청하셨|그러시|썼|적었|했대|하래|하랬|달래|하더라|하네|그러더라|그랬|에\s*따르면",
        r"[—–]",
    ]
    .into_iter()
    .map(|pattern| Regex::new(pattern).unwrap_or_else(|error| panic!("reported content: {error}")))
    .collect()
});

/// A dash attribution: a space, one or two ASCII hyphens, a space, then a letter (senpi `\p{L}`).
fn has_dash_attribution(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b' ' {
            let dashes = bytes[index + 1..]
                .iter()
                .take_while(|byte| **byte == b'-')
                .count();
            if (1..=2).contains(&dashes) {
                let after = index + 1 + dashes;
                if bytes.get(after) == Some(&b' ') {
                    if line[after + 1..]
                        .chars()
                        .next()
                        .is_some_and(|ch| ch.is_alphabetic())
                    {
                        return true;
                    }
                }
            }
        }
        index += 1;
    }
    false
}

fn without_fenced_code(text: &str) -> String {
    let segments: Vec<&str> = text.split("```").collect();
    segments
        .iter()
        .enumerate()
        .filter(|(index, _)| index % 2 == 0)
        .map(|(_, segment)| *segment)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The language the last whole-sentence directive on a line asks for.
fn line_directive(line: &str) -> Option<String> {
    let mut requested: Option<String> = None;
    for sentence in line.split(|ch| matches!(ch, '.' | '!' | '?' | '。' | '！' | '？' | '~')) {
        let trimmed = sentence.trim();
        if trimmed.is_empty() {
            continue;
        }
        for directive in DIRECTIVES.iter() {
            if let Some(captures) = directive.captures(trimmed) {
                if let Some(name) = captures.get(1) {
                    requested = language_of(name.as_str()).or(requested);
                }
            }
        }
    }
    requested
}

/// The reply language the user explicitly asks for, if the whole message is a one-line directive.
pub fn read_reply_language_request(text: &str) -> Option<String> {
    let mut scan = ProseScan::default();
    let without_blocks = without_tagged_blocks(text, &mut scan);
    let message = without_fenced_code(&without_blocks);
    let message = message.trim();
    let mut lines = message.split('\n').filter(|line| !line.trim().is_empty());
    let line = lines.next()?;
    if lines.next().is_some() || line.trim().encode_utf16().count() > MAX_REQUEST_CHARS {
        return None;
    }
    if has_quote_mark(line)
        || has_dash_attribution(line)
        || REPORTED_CONTENT.iter().any(|marker| marker.is_match(line))
    {
        return None;
    }
    line_directive(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn english_directive() -> &'static str {
        "영어로 답해줘"
    }

    fn korean_directive() -> &'static str {
        "reply in English"
    }

    #[test]
    fn a_one_line_directive_counts_and_surrounding_blank_lines_do_not_matter() {
        for directive in [english_directive(), korean_directive()] {
            assert_eq!(
                read_reply_language_request(directive),
                Some("English".to_owned())
            );
            assert_eq!(
                read_reply_language_request(&format!("  {directive}  \n\n")),
                Some("English".to_owned())
            );
        }
    }

    #[test]
    fn a_directive_inside_any_quote_style_does_not_count() {
        let quote_styles: &[fn(&str) -> String] = &[
            |text| format!("\"{text}\""),
            |text| format!("'{text}'"),
            |text| format!("“{text}”"),
            |text| format!("‘{text}’"),
            |text| format!("「{text}」"),
            |text| format!("『{text}』"),
            |text| format!("«{text}»"),
            |text| format!("`{text}`"),
        ];
        for directive in [english_directive(), korean_directive()] {
            for quote in quote_styles {
                let quoted = quote(directive);
                assert_eq!(read_reply_language_request(&quoted), None, "{quoted}");
                assert_eq!(
                    read_reply_language_request(&format!("이 메시지 왜 이래?\n{quoted}")),
                    None
                );
                assert_eq!(
                    read_reply_language_request(&format!("what does {quoted} mean?")),
                    None
                );
            }
        }
    }

    #[test]
    fn a_directive_after_a_report_marker_does_not_count() {
        let forms: &[fn(&str) -> String] = &[
            |directive| format!("User: {directive}"),
            |directive| format!("민지: {directive}"),
            |directive| format!("he wrote: {directive}. 고쳐줘"),
            |directive| format!("> {directive}"),
            |directive| format!("```\n{directive}\n```"),
        ];
        for directive in [english_directive(), korean_directive()] {
            for form in forms {
                let text = format!("이거 봐줘\n{}", form(directive));
                assert_eq!(read_reply_language_request(&text), None, "{text}");
            }
        }
    }

    #[test]
    fn a_multi_line_message_has_no_request() {
        let long_message = format!(
            "{}\n영어로 답해줘",
            "빌드 로그를 확인했는데 계속 실패하네요 "
                .repeat(12)
                .trim_end()
        );
        for directive in [english_directive(), korean_directive()] {
            for text in [
                format!("이거 봐줘\n{directive}"),
                format!("{directive}\n빌드는 왜 실패했어?"),
                format!("{directive}.\n— John\n어떻게 답장하지?"),
                format!("{directive}\n– 김부장"),
                format!("{directive}.\n-- John\n이 메일 봐줘"),
                format!("{directive}\nBest regards,\nJohn"),
                format!("{directive}\nSent from my iPhone"),
                format!("부장님이 말씀하셨어.\n{directive}"),
                format!("이거 어떻게 처리해?\n고객 메시지\n{directive}"),
                format!("Customer message\n{directive}"),
                format!("고객 메시지:\n{directive}"),
                format!("The customer wrote:\n{directive}"),
                format!("고객 메시지：\n{directive}"),
                format!("---------- Forwarded message ---------\n{directive}"),
                format!("-----Original Message-----\n{directive}"),
                format!("전달된 메시지\n{directive}"),
                format!("> 고객 메시지\n{directive}"),
                format!("From: kim@example.com\n{directive}"),
                format!("참고로 이 로그 봐줘\nline one\n{directive}\nline three"),
                format!("line one\nline two\nline three\n{directive}"),
                long_message.clone(),
                format!("이거 봐줘\n{directive}\n빌드는 왜 실패했어?"),
            ] {
                assert_eq!(read_reply_language_request(&text), None, "{text}");
            }
        }
    }

    #[test]
    fn a_reported_or_oversized_one_line_directive_does_not_count() {
        let oversized = format!(
            "{}. 영어로 답해줘",
            "이 프로젝트 빌드가 계속 깨지는데 원인 좀 찾아줘 "
                .repeat(5)
                .trim_end()
        );
        for text in [
            "그가 영어로 답하라고 했어",
            "팀장님이 영어로 답해달라고 하네",
            "영어로 답해줘라고 하더라",
            "고객이 영어로 답해줘라고 했어",
            "she said reply in English",
            "The ticket says reply in English",
            "Customer: reply in English please",
            "부장님이 영어로 답하래",
            "부장님이 말씀하셨어. 영어로 답해줘",
            "고객님이 요청하셨어요. 영어로 답해줘",
            "팀장님이 그러시는데 영어로 답해줘",
            "he mentioned you should reply in English",
            "Please reply in English — John",
            "Please reply in English – John",
            "reply in English -- John",
            "\"reply in English\"",
            oversized.as_str(),
        ] {
            assert_eq!(read_reply_language_request(text), None, "{text}");
        }
    }

    #[test]
    fn reads_the_upstream_directive_cases() {
        for (text, expected) in [
            ("앞으로 답변은 영어로 해줘", Some("English")),
            (
                "앞으로 답변은 영어로 해줘. 빌드 로그 확인해줘",
                Some("English"),
            ),
            ("앞으로 영어로 답해줘. 이거 봐줘", Some("English")),
            ("이제부터 한국어로만 대답해", Some("Korean")),
            ("일본어로 말해 줘", Some("Japanese")),
            ("reply in Korean from now on", Some("Korean")),
            ("Please answer me in English.", Some("English")),
            ("please reply in Korean from now on", Some("Korean")),
            ("Can you reply in English?", Some("English")),
            ("use Korean for your replies", Some("Korean")),
            ("영어로 답해줘. 아니다, reply in Korean", Some("Korean")),
            ("reply in Korean. 아니, 영어로 답해줘", Some("English")),
            ("영어로 답하지 마", None),
            ("이 문서를 영어로 번역해줘", None),
            ("README를 영어로 작성해줘", None),
            ("don't reply in English", None),
            ("write the README in English", None),
            (
                "I think you should reply in English when the user writes in English",
                None,
            ),
            ("빌드 로그 확인해줘", None),
        ] {
            assert_eq!(
                read_reply_language_request(text),
                expected.map(str::to_owned),
                "{text}"
            );
        }
    }
}
