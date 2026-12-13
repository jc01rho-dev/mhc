//! Port of senpi `packages/coding-agent/src/core/user-prose.ts`.
//!
//! The parts of a user message the user wrote to the agent themselves (omo#11527). Every pass is
//! linear in the text length, since a message can be a large paste; `ProseScan` counts the
//! characters the tag and link passes visit so a test can bound them without timing.

use std::{collections::HashMap, sync::LazyLock};

use regex::Regex;

/// Counts the characters the tag and link passes visit.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ProseScan {
    pub steps: usize,
}

/// A line that reads as pasted log or error output, not as words the user wrote to the agent.
/// senpi's `\w` and `\b` are ASCII, so the classes spell the ASCII sets out and the `\b` after
/// `Error` and `Exception` is a non-word character or the end of the line.
static LOG_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^\s*(?:at\s|\[|[0-9]{4}-[0-9]{2}-[0-9]{2}",
        r"|[A-Za-z0-9_$.]*(?:error|exception)(?:[^A-Za-z0-9_]|$)",
        r"|(?:error|warning|fatal|panic|traceback|오류|에러|경고)\s*[:\[(]",
        r"|[A-Za-z0-9_./\\-]+:[0-9]+)"
    ))
    .unwrap_or_else(|error| panic!("log line: {error}"))
});

static INLINE_CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("`[^`\n]*`").unwrap_or_else(|error| panic!("inline code: {error}"))
});

/// Longest quoted span, in characters; the bound keeps an unpaired opening mark linear.
const QUOTED_SPAN_MAX_CHARS: usize = 400;

/// Any quotation mark, including a single quote: a request near one is never taken as the user's own.
pub fn has_quote_mark(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch,
            '"' | '\'' | '“' | '”' | '‘' | '’' | '「' | '」' | '『' | '』' | '«' | '»' | '`'
        )
    })
}

fn is_tag_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

/// Byte offsets of every `</name>` in the text, by tag name, in order.
fn closing_tag_positions(text: &str) -> HashMap<&str, Vec<usize>> {
    let bytes = text.as_bytes();
    let mut closings: HashMap<&str, Vec<usize>> = HashMap::new();
    for (position, _) in text.match_indices("</") {
        let start = position + 2;
        if !bytes.get(start).is_some_and(u8::is_ascii_alphabetic) {
            continue;
        }
        let mut end = start + 1;
        while end < bytes.len() && is_tag_name_byte(bytes[end]) {
            end += 1;
        }
        if bytes.get(end) == Some(&b'>') {
            closings
                .entry(&text[start..end])
                .or_default()
                .push(position);
        }
    }
    closings
}

/// Drops `<name ...>...</name>` blocks (injected `<environment_context>`, reminders) in one pass.
/// Closing-tag positions are collected first and each tag name's cursor only moves forward, so an
/// unclosed `<` (generics, comparisons) costs one scan to the next `<`, never a rescan.
pub fn without_tagged_blocks(text: &str, scan: &mut ProseScan) -> String {
    let closings = closing_tag_positions(text);
    if closings.is_empty() {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut cursors: HashMap<&str, usize> = HashMap::new();
    let mut output = String::with_capacity(text.len());
    let mut copied_until = 0usize;
    let mut index = text.find('<');
    while let Some(open) = index {
        let mut name_end = open + 1;
        while name_end < bytes.len() && is_tag_name_byte(bytes[name_end]) {
            name_end += 1;
        }
        let name = &text[open + 1..name_end];
        let mut tag_end = name_end;
        while tag_end < bytes.len() && !matches!(bytes[tag_end], b'<' | b'>' | b'\n') {
            tag_end += 1;
        }
        scan.steps += tag_end - open + 1;
        let positions = if name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && bytes.get(tag_end) == Some(&b'>')
        {
            closings.get(name)
        } else {
            None
        };
        if let Some(positions) = positions {
            let mut cursor = cursors.get(name).copied().unwrap_or(0);
            while cursor < positions.len() && positions[cursor] <= tag_end {
                cursor += 1;
                scan.steps += 1;
            }
            cursors.insert(name, cursor);
            if let Some(&closing) = positions.get(cursor) {
                output.push_str(&text[copied_until..open]);
                output.push(' ');
                copied_until = closing + name.len() + 3;
                let next = text[copied_until..]
                    .find('<')
                    .map(|offset| copied_until + offset);
                scan.steps += next.unwrap_or(text.len()) - copied_until;
                index = next;
                continue;
            }
        }
        let from = tag_end.max(open + 1);
        let next = text[from..].find('<').map(|offset| from + offset);
        scan.steps += next.unwrap_or(text.len()) - from;
        index = next;
    }
    output.push_str(&text[copied_until..]);
    output
}

/// Drops fenced code: every second ``` segment; an unclosed fence keeps its text, like before.
fn without_fenced_code(text: &str) -> String {
    let segments: Vec<&str> = text.split("```").collect();
    let unclosed = segments.len().is_multiple_of(2);
    let kept = if unclosed {
        segments.len() - 1
    } else {
        segments.len()
    };
    let mut parts: Vec<String> = Vec::new();
    for (index, segment) in segments.iter().take(kept).enumerate() {
        if index % 2 != 0 {
            continue;
        }
        if unclosed && index == kept - 1 {
            parts.push(format!("{segment}{}", segments[segments.len() - 1]));
        } else {
            parts.push((*segment).to_owned());
        }
    }
    parts.join(" ")
}

/// senpi `/\bhttps?:\/\/\S+/g`: every `http://` or `https://` that starts a word and is followed
/// by at least one non-space character, up to the next whitespace.
fn strip_urls(text: &str, scan: &mut ProseScan) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0usize;
    let mut search = 0usize;
    while let Some(found) = text[search..].find("http") {
        let start = search + found;
        scan.steps += found + 4;
        let rest = &text[start..];
        let scheme_len = if rest.starts_with("https://") {
            8
        } else if rest.starts_with("http://") {
            7
        } else {
            0
        };
        let at_word_start = text[..start]
            .chars()
            .next_back()
            .is_none_or(|ch| !(ch.is_ascii_alphanumeric() || ch == '_'));
        // Only a scheme at a word start is scanned to the next space; scanning every `http` that way
        // revisits the rest of an unspaced line each time (minified JSON with `"httpStatus"` keys).
        let url_len = if scheme_len > 0 && at_word_start {
            rest[scheme_len..]
                .find(char::is_whitespace)
                .unwrap_or(rest.len() - scheme_len)
        } else {
            0
        };
        scan.steps += url_len;
        if url_len > 0 {
            let end = start + scheme_len + url_len;
            out.push_str(&text[copied..start]);
            out.push(' ');
            copied = end;
            search = end;
        } else {
            search = start + 4;
        }
    }
    scan.steps += text.len() - search;
    out.push_str(&text[copied..]);
    out
}

/// The message with tagged blocks, fenced and inline code, and links removed.
fn user_prose(text: &str, scan: &mut ProseScan) -> String {
    let text = without_fenced_code(&without_tagged_blocks(text, scan));
    let text = INLINE_CODE.replace_all(&text, " ");
    strip_urls(&text, scan)
}

/// A line that is not the user's own words: a `>` quote or pasted log or error output.
fn is_pasted_line(line: &str) -> bool {
    line.trim_start().starts_with('>') || LOG_LINE.is_match(line)
}

fn closing_mark(open: char) -> Option<char> {
    match open {
        '"' => Some('"'),
        '“' => Some('”'),
        '‘' => Some('’'),
        '「' => Some('」'),
        '『' => Some('』'),
        '«' => Some('»'),
        _ => None,
    }
}

/// Byte length of a quoted body and its closing mark when `after_open` starts one: at most
/// `QUOTED_SPAN_MAX_CHARS` characters other than the closing mark and a newline, then the mark.
fn quoted_span_len(after_open: &str, close: char) -> Option<usize> {
    for (count, (offset, ch)) in after_open.char_indices().enumerate() {
        if ch == close {
            return Some(offset + ch.len_utf8());
        }
        if ch == '\n' || count == QUOTED_SPAN_MAX_CHARS {
            return None;
        }
    }
    None
}

/// senpi `QUOTED_SPAN` replaced by a space: quoted spans of any style are reported speech, not the
/// user's language. An unpaired opening mark stays.
fn without_quoted_spans(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(ch) = rest.chars().next() {
        let opened = ch.len_utf8();
        let span = closing_mark(ch)
            .and_then(|close| quoted_span_len(&rest[opened..], close))
            .map(|body| opened + body);
        match span {
            Some(len) => {
                out.push(' ');
                rest = &rest[len..];
            }
            None => {
                out.push(ch);
                rest = &rest[opened..];
            }
        }
    }
    out
}

/// The user's own lines, with quoted spans removed: reported speech is not the user's language.
pub fn own_lines(text: &str, scan: &mut ProseScan) -> Vec<String> {
    user_prose(text, scan)
        .split('\n')
        .map(without_quoted_spans)
        .filter(|line| !line.trim().is_empty() && !is_pasted_line(line))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        own_lines(text, &mut ProseScan::default())
    }

    fn stripped(text: &str) -> String {
        without_tagged_blocks(text, &mut ProseScan::default())
    }

    #[test]
    fn tagged_blocks_are_dropped_and_the_text_around_them_is_kept() {
        assert_eq!(stripped("<note>한글</note> 고쳐줘"), "  고쳐줘");
        assert_eq!(
            stripped("<environment_context>\n  <cwd>/repo</cwd>\n</environment_context>\n고쳐줘"),
            " \n고쳐줘"
        );
        assert_eq!(stripped("<note kind=\"x\">hi</note> rest"), "  rest");
    }

    #[test]
    fn a_lone_angle_bracket_or_an_unrelated_closing_tag_drops_nothing() {
        assert_eq!(stripped("a < b and c > d"), "a < b and c > d");
        assert_eq!(
            stripped("Map<string, K> and </b>"),
            "Map<string, K> and </b>"
        );
    }

    #[test]
    fn code_links_and_unclosed_fences_follow_the_prose_rules() {
        assert!(lines("```\n빌드 실패\n```").is_empty());
        assert!(lines("`빌드 실패` https://example.com/한국어").is_empty());
        assert_eq!(lines("```\n빌드 실패"), vec!["빌드 실패"]);
        let unlinked = |text: &str| strip_urls(text, &mut ProseScan::default());
        assert_eq!(
            unlinked("check https://example.com/로그 now"),
            "check   now"
        );
        assert_eq!(unlinked("see http://a.b"), "see  ");
        assert_eq!(unlinked("xhttps://a b"), "xhttps://a b");
        assert_eq!(unlinked("see http:// now"), "see http:// now");
    }

    #[test]
    fn quotes_pasted_lines_and_log_output_are_not_the_users_words() {
        assert_eq!(
            lines("> 인용\n[INFO] start\nTypeError: x is undefined\n    at run (a.js:1:1)\n고쳐줘"),
            vec!["고쳐줘"]
        );
        assert_eq!(
            lines("what does \"빌드가 실패했습니다\" mean?"),
            vec!["what does   mean?"]
        );
        assert_eq!(lines("he said \"hello"), vec!["he said \"hello"]);
    }

    #[test]
    fn a_quoted_span_is_bounded_so_an_unpaired_mark_stays_linear() {
        let within = format!("\"{}\"", "a".repeat(QUOTED_SPAN_MAX_CHARS));
        let beyond = format!("\"{}\"", "a".repeat(QUOTED_SPAN_MAX_CHARS + 1));

        assert!(lines(&within).is_empty());
        assert_eq!(lines(&beyond), vec![beyond.clone()]);
    }

    #[test]
    fn stripping_visits_each_character_of_a_large_paste_a_bounded_number_of_times() {
        let mut typescript_paste = (0..2600)
            .map(|index| {
                format!("const value{index}: Map<string, Array<Record<K{index}, V>>> = foo<Bar>(a < b, c);")
            })
            .collect::<Vec<_>>()
            .join("\n");
        typescript_paste.push_str("\n</Bar>");
        let unclosed_tags = format!("{}</a>", "<a ".repeat(55_000));
        let long_tag_name = format!("<{}></{}>", "a".repeat(160_000), "a".repeat(10));

        for (case, text) in [
            ("a TypeScript generics paste", typescript_paste),
            ("unclosed tags", unclosed_tags),
            ("one long unclosed tag name", long_tag_name),
        ] {
            assert!(text.len() > 100_000, "{case}");
            let mut scan = ProseScan::default();

            without_tagged_blocks(&text, &mut scan);

            // A rescanning strip visits each character once per unclosed tag.
            assert!(scan.steps > 0, "{case}");
            assert!(scan.steps <= 3 * text.len(), "{case}: {} steps", scan.steps);
        }
    }

    #[test]
    fn url_stripping_visits_each_character_of_an_unspaced_paste_a_bounded_number_of_times() {
        let minified_json = "{\"httpStatus\":1,".repeat(8_000);
        assert!(minified_json.len() > 100_000);
        let mut scan = ProseScan::default();

        let unlinked = strip_urls(&minified_json, &mut scan);

        // A strip that scans to the next space at every `http` visits the rest of the line each time.
        assert_eq!(unlinked, minified_json);
        assert!(scan.steps > 0);
        assert!(
            scan.steps <= 3 * minified_json.len(),
            "{} steps",
            scan.steps
        );
    }
}
