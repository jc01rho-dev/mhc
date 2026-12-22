//! Text-level redaction of identity credentials and private JSON fields
//! (senpi `process/identity-text.ts`, senpi#7528).

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;

pub const IDENTITY_MASK: &str = "[REDACTED]";
pub const MAX_GAP: usize = 64;
pub const NAME_PATTERN: &str = "(?:signing|sealing)(?:_private_key|privatekey)?";
const NESTED_DEPTH: usize = 8;

/// Matches `signing`, `sealing`, `signing_private_key`, `sealing_private_key`,
/// `signingPrivateKey`, `sealingPrivateKey` (case-insensitive).
pub fn is_private_field(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "signing"
            | "sealing"
            | "signing_private_key"
            | "sealing_private_key"
            | "signingprivatekey"
            | "sealingprivatekey"
    )
}

/// Whether `value` is a 32-byte or 48-byte hex/base64/base64url secret encoding.
pub fn is_secret_bytes(value: &str) -> bool {
    let bytes = value.as_bytes();
    if (bytes.len() == 64 || bytes.len() == 96) && bytes.iter().all(u8::is_ascii_hexdigit) {
        return true;
    }
    let is_b64 = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'_' | b'-');
    match bytes.len() {
        43 => bytes.iter().all(is_b64),
        44 => bytes[43] == b'=' && bytes[..43].iter().all(is_b64),
        64 => bytes.iter().all(is_b64),
        _ => false,
    }
}

/// Whether a JSON integer array literal holds exactly 32 byte values (`0..=255`).
pub fn is_secret_byte_array_str(raw: &str) -> bool {
    let Some(inner) = raw.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return false;
    };
    let mut count = 0usize;
    for part in inner.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty()
            || (trimmed.len() > 1 && trimmed.starts_with('0'))
            || !trimmed.bytes().all(|b| b.is_ascii_digit())
            || trimmed.parse::<u8>().is_err()
        {
            return false;
        }
        count += 1;
        if count > 32 {
            return false;
        }
    }
    count == 32
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub replacement: String,
    /// Quote of a value masked fail-safe; a stream discards its continuation to that quote.
    pub until: Option<char>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Awaiting {
    Colon,
    Value,
}

/// Human-record candidates whose object the visible text has not closed: a stream holds them
/// and releases them masked when it has to release them undecided.
#[derive(Clone, Debug, Default)]
pub struct Undecided {
    pub open: Vec<Span>,
    /// The text ends at a secret key name the parser did not read as a key: mask what follows.
    pub awaiting: Option<Awaiting>,
}

struct ObjectScope {
    human: bool,
    version: bool,
    candidates: Vec<Span>,
    /// Opened at depth zero after the last doubt mark: closing it clears the mark.
    clean: bool,
}

pub struct Normalized {
    pub view: String,
    pub at: Option<Vec<usize>>,
}

impl Normalized {
    pub fn raw(&self, view_pos: usize) -> usize {
        self.at.as_ref().map_or(view_pos, |at| at[view_pos])
    }
}

fn token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)tvk1:[a-z0-9_=-]+|AGE-SECRET-KEY-1[a-z0-9]+").expect("valid token regex")
    })
}

fn private_value_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let sep =
            format!(r#"["']?(?:\s{{0,{MAX_GAP}}}[:=]| {{0,{MAX_GAP}}}\t)\s{{0,{MAX_GAP}}}["']?"#);
        let pattern = format!(r"(?i){NAME_PATTERN}({sep})([a-z0-9+/_=-]+|\[[0-9,\s]{{0,4096}}\])");
        Regex::new(&pattern).expect("valid private value regex")
    })
}

fn spelled(key: &str) -> String {
    let mut out = String::new();
    for ch in key.chars() {
        out.push_str(&format!(r"(?:{ch}|\\u00{:02x})", ch as u32));
    }
    out
}

fn key_text_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let pattern = format!(
            r#"(?i)(["'])(?:{}|{})(["'])\s*:\s*(["'])"#,
            spelled("secretKey"),
            spelled("sealedKey")
        );
        Regex::new(&pattern).expect("valid key text regex")
    })
}

fn key_text_end_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let pattern = format!(
            r#"(?i)(["'])(?:{}|{})(["'])\s*(:\s*)?$"#,
            spelled("secretKey"),
            spelled("sealedKey")
        );
        Regex::new(&pattern).expect("valid key text end regex")
    })
}

fn human_before_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"["']kind["']\s*:\s*["']human["']"#).expect("valid human regex"))
}

fn version_before_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"["']v["']\s*:\s*1"#).expect("valid version regex"))
}

fn may_match_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)tvk1:|age-secret-key-1|signing|sealing|secretkey|sealedkey|\\u")
            .expect("valid may_match regex")
    })
}

fn leading_escapes_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"^(\\*)["']"#).expect("valid leading escapes regex"))
}

pub(crate) fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn prev_is_word(text: &str, pos: usize) -> bool {
    text[..pos].chars().next_back().is_some_and(is_word_char)
}

fn is_break(byte: Option<u8>) -> bool {
    matches!(byte, Some(b'\n' | b'\r'))
}

/// One escape level of view per raw text: every backslash run collapses to the character it
/// escapes (`\uXXXX` decoded), so a name or value nested in any number of JSON strings, or a
/// key spelled with escapes, reads as plain text. `at[i]` is the raw byte offset of view byte `i`.
pub fn normalize(text: &str) -> Normalized {
    if !text.contains('\\') {
        return Normalized {
            view: text.to_owned(),
            at: None,
        };
    }
    let bytes = text.as_bytes();
    let mut view = String::with_capacity(text.len());
    let mut at = Vec::with_capacity(text.len() + 1);
    let mut i = 0usize;
    while i < bytes.len() {
        let slash = bytes[i..]
            .iter()
            .position(|&b| b == b'\\')
            .map(|rel| i + rel);
        let stop = slash.unwrap_or(bytes.len());
        if stop > i {
            view.push_str(&text[i..stop]);
            for pos in i..stop {
                at.push(pos);
            }
        }
        let Some(slash) = slash else {
            break;
        };
        let mut k = slash;
        while k < bytes.len() && bytes[k] == b'\\' {
            k += 1;
        }
        let mut ch: Option<char> = None;
        if k >= bytes.len() {
            i = bytes.len();
        } else if bytes[k] == b'u' {
            if let Some(hex) = text.get(k + 1..k + 5)
                && hex.len() == 4
                && hex.bytes().all(|b| b.is_ascii_hexdigit())
                && let Ok(code) = u32::from_str_radix(hex, 16)
            {
                ch = char::from_u32(code);
                i = k + 5;
            } else {
                i = k + 1;
            }
        } else if let Some(next) = text[k..].chars().next() {
            ch = Some(match next {
                't' => '\t',
                'n' | 'r' | 'b' | 'f' => '\n',
                other => other,
            });
            i = k + next.len_utf8();
        } else {
            i = bytes.len();
        }
        if let Some(c) = ch {
            let before = view.len();
            view.push(c);
            for _ in before..view.len() {
                at.push(slash);
            }
        }
    }
    at.push(text.len());
    Normalized { view, at: Some(at) }
}

/// A string ends at its quote or at a raw line break, which no JSON or Python string literal holds:
/// one stray quote cannot keep the rest of a log inside a string.
pub fn string_end(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == quote || b == b'\n' || b == b'\r' {
            return i;
        }
        if b == b'\\'
            && bytes
                .get(i + 1)
                .is_some_and(|&next| next != b'\n' && next != b'\r')
        {
            i += 2;
            continue;
        }
        i += 1;
    }
    bytes.len()
}

struct HumanLineTracker<'a> {
    text: &'a str,
    humans: Vec<(usize, usize)>,
    versions: Vec<(usize, usize)>,
    line_start: usize,
    next_break: Option<usize>,
    h: usize,
    v: usize,
    last_human: Option<usize>,
    last_version: Option<usize>,
}

impl<'a> HumanLineTracker<'a> {
    fn new(text: &'a str) -> Self {
        let humans = human_before_re()
            .find_iter(text)
            .map(|m| (m.start(), m.end()))
            .collect();
        let bytes = text.as_bytes();
        let versions = version_before_re()
            .find_iter(text)
            .filter(|m| !matches!(bytes.get(m.end()), Some(b'0'..=b'9' | b'.' | b'e' | b'E')))
            .map(|m| (m.start(), m.end()))
            .collect();
        let next_break = text.find('\n');
        Self {
            text,
            humans,
            versions,
            line_start: 0,
            next_break,
            h: 0,
            v: 0,
            last_human: None,
            last_version: None,
        }
    }

    fn check(&mut self, i: usize) -> bool {
        while let Some(brk) = self.next_break
            && brk < i
        {
            self.line_start = brk + 1;
            self.next_break = self.text[self.line_start..]
                .find('\n')
                .map(|rel| self.line_start + rel);
        }
        while self.h < self.humans.len() && self.humans[self.h].1 <= i {
            self.last_human = Some(self.humans[self.h].0);
            self.h += 1;
        }
        while self.v < self.versions.len() && self.versions[self.v].1 <= i {
            self.last_version = Some(self.versions[self.v].0);
            self.v += 1;
        }
        self.last_human.is_some_and(|pos| pos >= self.line_start)
            && self.last_version.is_some_and(|pos| pos >= self.line_start)
    }
}

fn doubtful_keys(
    text: &str,
    starts: &HashSet<usize>,
    undecided: Option<&mut Undecided>,
) -> Vec<Span> {
    let mut found = Vec::new();
    let bytes = text.as_bytes();
    let mut pos = 0usize;
    while let Some(caps) = key_text_re().captures_at(text, pos) {
        let Some(m) = caps.get(0) else {
            break;
        };
        let q1 = caps.get(1).map(|c| c.as_str());
        let q2 = caps.get(2).map(|c| c.as_str());
        if q1 != q2 || (m.start() > 0 && bytes[m.start() - 1] == b'\\') {
            pos = m.start() + 1;
            continue;
        }
        if !starts.contains(&m.start()) {
            let quote = m.end() - 1;
            found.push(Span {
                start: quote + 1,
                end: string_end(text, quote),
                replacement: IDENTITY_MASK.to_owned(),
                until: Some(bytes[quote] as char),
            });
        }
        pos = m.end();
    }
    if let Some(undecided) = undecided {
        let mut end_pos = 0usize;
        while let Some(caps) = key_text_end_re().captures_at(text, end_pos) {
            let Some(m) = caps.get(0) else {
                break;
            };
            let q1 = caps.get(1).map(|c| c.as_str());
            let q2 = caps.get(2).map(|c| c.as_str());
            if q1 != q2 || (m.start() > 0 && bytes[m.start() - 1] == b'\\') {
                end_pos = m.start() + 1;
                continue;
            }
            if !starts.contains(&m.start()) {
                undecided.awaiting = Some(if caps.get(3).is_some() {
                    Awaiting::Value
                } else {
                    Awaiting::Colon
                });
            }
            break;
        }
    }
    found
}

fn parse_hex4(text: &str, start: usize) -> Option<u16> {
    let slice = text.get(start..start + 4)?;
    if !slice.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u16::from_str_radix(slice, 16).ok()
}

/// Decodes a JSON double-quoted string body (`raw`), falling back to `raw` on any invalid escape.
pub fn decode_string(raw: &str, quote: char) -> String {
    if quote != '"' || !raw.contains('\\') {
        return raw.to_owned();
    }
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x20 || b == b'"' {
            return raw.to_owned();
        }
        if b != b'\\' {
            let Some(ch) = raw[i..].chars().next() else {
                return raw.to_owned();
            };
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        let Some(&esc) = bytes.get(i + 1) else {
            return raw.to_owned();
        };
        match esc {
            b'"' => {
                out.push('"');
                i += 2;
            }
            b'\\' => {
                out.push('\\');
                i += 2;
            }
            b'/' => {
                out.push('/');
                i += 2;
            }
            b'b' => {
                out.push('\u{0008}');
                i += 2;
            }
            b'f' => {
                out.push('\u{000c}');
                i += 2;
            }
            b'n' => {
                out.push('\n');
                i += 2;
            }
            b'r' => {
                out.push('\r');
                i += 2;
            }
            b't' => {
                out.push('\t');
                i += 2;
            }
            b'u' => {
                let Some(code) = parse_hex4(raw, i + 2) else {
                    return raw.to_owned();
                };
                if (0xD800..=0xDBFF).contains(&code) {
                    if bytes.get(i + 6) == Some(&b'\\')
                        && bytes.get(i + 7) == Some(&b'u')
                        && let Some(low) = parse_hex4(raw, i + 8)
                        && (0xDC00..=0xDFFF).contains(&low)
                    {
                        let combined =
                            0x10000 + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                        if let Some(ch) = char::from_u32(combined) {
                            out.push(ch);
                            i += 12;
                            continue;
                        }
                    }
                    return raw.to_owned();
                }
                let Some(ch) = char::from_u32(code as u32) else {
                    return raw.to_owned();
                };
                out.push(ch);
                i += 6;
            }
            _ => return raw.to_owned(),
        }
    }
    out
}

fn json_escape_inner(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Decodes a nested JSON-escaped string while tracking each decoded byte's raw byte offset.
fn nested_spans(
    text: &str,
    start: usize,
    end: usize,
    depth: usize,
    undecided: Option<&mut Undecided>,
) -> Vec<Span> {
    let raw = &text[start..end];
    if depth >= NESTED_DEPTH || !raw.contains('\\') || !raw.contains('{') {
        return Vec::new();
    }
    let bytes = text.as_bytes();
    let mut decoded = String::with_capacity(raw.len());
    let mut offsets = Vec::with_capacity(raw.len() + 1);
    let mut i = start;
    while i < end {
        if bytes[i] == b'\\' {
            if i + 1 >= end {
                break;
            }
            let width = if bytes[i + 1] == b'u' {
                if i + 6 > end {
                    break;
                }
                let width = match parse_hex4(text, i + 2) {
                    Some(code) if (0xD800..=0xDBFF).contains(&code) => {
                        if i + 12 <= end
                            && bytes.get(i + 6) == Some(&b'\\')
                            && bytes.get(i + 7) == Some(&b'u')
                            && let Some(low) = parse_hex4(text, i + 8)
                            && (0xDC00..=0xDFFF).contains(&low)
                        {
                            12
                        } else if i + 6 == end
                            || (i + 12 > end
                                && bytes.get(i + 6) == Some(&b'\\')
                                && (i + 7 == end
                                    || (bytes.get(i + 7) == Some(&b'u')
                                        && bytes[i + 8..end]
                                            .iter()
                                            .all(|b| b.is_ascii_hexdigit()))))
                        {
                            break;
                        } else {
                            // A lone surrogate is valid JSON (RFC 8259) but not a Rust char; keep
                            // scanning the rest of the string so later credentials are still masked.
                            6
                        }
                    }
                    Some(_) => 6,
                    // A malformed `\u` escape (an invalid hex digit or a `\u` cut short) substitutes
                    // and keeps scanning like any other malformed escape, so a human record later in
                    // the same string is still masked.
                    None => 2,
                };
                width
            } else {
                let Some(next) = text[i + 1..end].chars().next() else {
                    break;
                };
                1 + next.len_utf8()
            };
            if i + width > end || !text.is_char_boundary(i + width) {
                break;
            }
            let piece = &text[i..i + width];
            let decoded_piece = decode_string(piece, '"');
            let replacement = String::from('\u{FFFD}');
            let unescaped = if decoded_piece == piece {
                // Lone surrogate or malformed escape: substitute and keep going.
                replacement
            } else {
                decoded_piece
            };
            let before = decoded.len();
            decoded.push_str(&unescaped);
            for _ in before..decoded.len() {
                offsets.push(i);
            }
            i += width;
        } else if let Some(ch) = text[i..end].chars().next() {
            let before = decoded.len();
            decoded.push(ch);
            for _ in before..decoded.len() {
                offsets.push(i);
            }
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    offsets.push(i);
    let mut inner = undecided.as_ref().map(|_| Undecided::default());
    let map = |s: Span| Span {
        start: offsets[s.start],
        end: offsets.get(s.end).copied().unwrap_or(end),
        replacement: json_escape_inner(&s.replacement),
        until: None,
    };
    let found = spans(&decoded, depth + 1, inner.as_mut())
        .into_iter()
        .map(map)
        .collect();
    if let (Some(inner), Some(outer)) = (inner, undecided) {
        outer.open.extend(inner.open.into_iter().map(map));
    }
    found
}

fn spans(text: &str, depth: usize, mut undecided: Option<&mut Undecided>) -> Vec<Span> {
    let mut found = Vec::new();
    let mut stack: Vec<ObjectScope> = Vec::new();
    let mut starts = HashSet::new();
    let mut human_line = HumanLineTracker::new(text);
    let mut doubt = false;
    let lose = |doubt: &mut bool, stack: &mut [ObjectScope]| {
        *doubt = true;
        for scope in stack.iter_mut() {
            scope.clean = false;
        }
    };
    let finish = |stack: &mut Vec<ObjectScope>, found: &mut Vec<Span>, doubt: &mut bool| {
        if let Some(scope) = stack.pop() {
            if scope.human && scope.version {
                found.extend(scope.candidates);
            }
            if *doubt && scope.clean && stack.is_empty() {
                *doubt = false;
            }
        }
    };
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'{' {
            stack.push(ObjectScope {
                human: false,
                version: false,
                candidates: Vec::new(),
                clean: doubt && stack.is_empty(),
            });
            i += 1;
            continue;
        }
        if b == b'}' {
            finish(&mut stack, &mut found, &mut doubt);
            i += 1;
            continue;
        }
        if b != b'"' && b != b'\'' {
            i += 1;
            continue;
        }
        let quote = b as char;
        if quote == '\'' && i > 0 && prev_is_word(text, i) {
            i += 1;
            continue;
        }
        starts.insert(i);
        let end = string_end(text, i);
        if is_break(bytes.get(end).copied()) {
            lose(&mut doubt, &mut stack);
        }
        let field = decode_string(&text[i + 1..end], quote);
        found.extend(nested_spans(
            text,
            i + 1,
            end,
            depth,
            if end == bytes.len() {
                undecided.as_deref_mut()
            } else {
                None
            },
        ));
        let mut v = (end + 1).min(bytes.len());
        while v < bytes.len() {
            let Some(ch) = text[v..].chars().next() else {
                break;
            };
            if !ch.is_whitespace() {
                break;
            }
            v += ch.len_utf8();
        }
        if bytes.get(v) != Some(&b':') {
            i = (end + 1).min(bytes.len());
            continue;
        }
        v += 1;
        while v < bytes.len() {
            let Some(ch) = text[v..].chars().next() else {
                break;
            };
            if !ch.is_whitespace() {
                break;
            }
            v += ch.len_utf8();
        }
        if field == "v"
            && let Some(scope) = stack.last_mut()
        {
            scope.version = bytes.get(v) == Some(&b'1')
                && !matches!(bytes.get(v + 1), Some(b'0'..=b'9' | b'.' | b'e' | b'E'));
        }
        if matches!(bytes.get(v), Some(b'"' | b'\'')) {
            let vquote = bytes[v] as char;
            starts.insert(v);
            let close = string_end(text, v);
            if is_break(bytes.get(close).copied()) {
                lose(&mut doubt, &mut stack);
            }
            let span = Span {
                start: v + 1,
                end: close,
                replacement: IDENTITY_MASK.to_owned(),
                until: None,
            };
            if field == "kind"
                && let Some(scope) = stack.last_mut()
            {
                scope.human = decode_string(&text[v + 1..close], vquote) == "human";
            }
            if field == "secretKey" || field == "sealedKey" {
                if let Some(scope) = stack.last_mut() {
                    scope.candidates.push(span.clone());
                }
                if stack.is_empty() || doubt || human_line.check(end) {
                    found.push(Span {
                        until: Some(vquote),
                        ..span
                    });
                }
            }
            found.extend(nested_spans(
                text,
                v + 1,
                close,
                depth,
                if close == bytes.len() {
                    undecided.as_deref_mut()
                } else {
                    None
                },
            ));
            i = (close + 1).min(bytes.len());
            continue;
        }
        i = (end + 1).min(bytes.len());
    }
    if let Some(undecided) = undecided.as_deref_mut() {
        for scope in stack {
            undecided.open.extend(scope.candidates);
        }
    } else {
        while !stack.is_empty() {
            finish(&mut stack, &mut found, &mut doubt);
        }
    }
    found.extend(doubtful_keys(
        text,
        &starts,
        if depth == 0 { undecided } else { None },
    ));
    found
}

/// Every masked span of `text`; with `undecided`, unclosed human-record candidates are
/// reported there instead of being dropped.
pub fn identity_spans(text: &str, undecided: Option<&mut Undecided>) -> Vec<Span> {
    let norm = normalize(text);
    let mut found = Vec::new();
    for m in token_re().find_iter(&norm.view) {
        found.push(Span {
            start: norm.raw(m.start()),
            end: norm.raw(m.end()),
            replacement: IDENTITY_MASK.to_owned(),
            until: None,
        });
    }
    let mut pos = 0usize;
    while let Some(caps) = private_value_re().captures_at(&norm.view, pos) {
        let Some(whole) = caps.get(0) else {
            break;
        };
        if prev_is_word(&norm.view, whole.start()) {
            pos = whole.start() + 1;
            continue;
        }
        let Some(separator) = caps.get(1) else {
            pos = whole.end();
            continue;
        };
        let Some(value) = caps.get(2) else {
            pos = whole.end();
            continue;
        };
        let val_str = value.as_str();
        let val_start = value.start();
        let val_end = value.end();
        let mut replacement = IDENTITY_MASK.to_owned();
        let matches = if val_str.starts_with('[') {
            if is_secret_byte_array_str(val_str) {
                let raw_sep_start = norm.raw(separator.start());
                let raw_val_start = norm.raw(val_start);
                let escape = leading_escapes_re()
                    .captures(&text[raw_sep_start..raw_val_start])
                    .and_then(|c| c.get(1))
                    .map_or("", |m| m.as_str());
                replacement = format!(r#"{escape}"{IDENTITY_MASK}{escape}""#);
                true
            } else {
                false
            }
        } else {
            is_secret_bytes(val_str)
        };
        if matches {
            found.push(Span {
                start: norm.raw(val_start),
                end: norm.raw(val_end),
                replacement,
                until: None,
            });
        }
        pos = whole.end();
    }
    found.extend(spans(text, 0, undecided));
    found
}

pub fn may_hold_identity(text: &str) -> bool {
    may_match_re().is_match(text)
}

pub fn redact_identity_text(text: &str) -> String {
    if !may_hold_identity(text) {
        return text.to_owned();
    }
    splice(text, identity_spans(text, None))
}

pub fn splice(text: &str, mut changes: Vec<Span>) -> String {
    if changes.is_empty() {
        return text.to_owned();
    }
    changes.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| b.end.cmp(&a.end)));
    let mut out = String::with_capacity(text.len());
    let mut offset = 0usize;
    for span in changes {
        if span.start < offset || span.start > text.len() || span.end > text.len() {
            continue;
        }
        out.push_str(&text[offset..span.start]);
        out.push_str(&span.replacement);
        offset = span.end;
    }
    out.push_str(&text[offset..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::identity_output::IdentityOutputStream;

    #[test]
    fn nested_spans_handles_non_ascii_after_backslash_without_panicking() {
        let korean = r#"{"payload":"{\한","secretKey":"not-human"}"#;
        assert_eq!(redact_identity_text(korean), korean);

        let invalid_u = r#"{"payload":"{\u한abc"}"#;
        assert_eq!(redact_identity_text(invalid_u), invalid_u);

        let mut stream = IdentityOutputStream::new();
        let mut raw = Vec::new();
        raw.extend_from_slice(b"{\"payload\":\"{\\");
        raw.push(0xFF);
        raw.extend_from_slice(b"\"}");
        let mut out = stream.push_bytes(&raw);
        out.extend_from_slice(&stream.finish_bytes());
        assert_eq!(out, raw);
    }

    #[test]
    fn a_malformed_unicode_escape_before_a_nested_human_record_still_redacts_it() {
        let input = r#"{"payload":"{\"path\":\"C:\\\\users\\\\\\uZZZZ\",\"kind\":\"human\",\"v\":1,\"secretKey\":\"fixture-pass\",\"sealedKey\":\"fixture-box\"}"}"#;
        let redacted = redact_identity_text(input);
        assert!(!redacted.contains("fixture-pass"), "{redacted}");
        assert!(!redacted.contains("fixture-box"), "{redacted}");
        assert!(redacted.contains(IDENTITY_MASK), "{redacted}");
    }

    #[test]
    fn nested_json_with_utf16_surrogate_pair_still_redacts_human_secrets() {
        let input = r#"{"payload":"{\"emoji\":\"\uD83D\uDE00\",\"kind\":\"human\",\"v\":1,\"secretKey\":\"fixture-pass\",\"sealedKey\":\"fixture-box\"}"}"#;
        let redacted = redact_identity_text(input);
        assert!(!redacted.contains("fixture-pass"), "{redacted}");
        assert!(!redacted.contains("fixture-box"), "{redacted}");
        assert!(redacted.contains(IDENTITY_MASK), "{redacted}");
    }
}
