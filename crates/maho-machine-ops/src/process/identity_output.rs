//! Streaming redactor for process and tool output
//! (senpi `process/identity-output.ts`, senpi#7528).

use std::sync::OnceLock;

use regex::Regex;

use super::identity_scope::ScopeState;
use super::identity_tail::{ceil_char_boundary, undecided_tail};
use super::identity_text::{
    Awaiting, IDENTITY_MASK, MAX_GAP, Span, Undecided, identity_spans, may_hold_identity,
    normalize, splice, string_end,
};

const HISTORY: usize = 65536;
const HOLD: usize = 65536;
const RELEASE_CONTEXT: usize = 4 * MAX_GAP;

fn wide_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)secretkey|sealedkey|\\u").expect("valid wide regex"))
}

fn trailing_odd_backslash(text: &str) -> bool {
    let count = text.bytes().rev().take_while(|&b| b == b'\\').count();
    count % 2 == 1
}

#[derive(Clone, Debug)]
enum DiscardState {
    Token { tvk: bool },
    Quoted { quote: char, escaped: bool },
}

/// Hold only the tail that can still become a masked value, never retroactively redact bytes
/// already published. A human-record credential waits for its object to close, at most `HOLD`
/// bytes; an undecided span is released masked, never dropped.
#[derive(Clone, Debug, Default)]
pub struct IdentityOutputStream {
    pending: String,
    history: String,
    history_start: ScopeState,
    recent: String,
    recent_start: ScopeState,
    human_held: bool,
    discard: Option<DiscardState>,
    awaiting: Option<Awaiting>,
}

impl IdentityOutputStream {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, text: &str) -> String {
        self.release(text, false, false)
    }

    /// Maps each byte bijectively through U+0000..=U+00FF (latin1) so arbitrary non-UTF-8
    /// chunks or split multibyte UTF-8 sequences round-trip losslessly across boundaries.
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<u8> {
        let latin1: String = bytes.iter().map(|&b| b as char).collect();
        self.push(&latin1).chars().map(|c| c as u8).collect()
    }

    pub fn finish(&mut self) -> String {
        self.release("", true, false)
    }

    pub fn finish_bytes(&mut self) -> Vec<u8> {
        self.finish().chars().map(|c| c as u8).collect()
    }

    /// After a pause, release a held name or token prefix: alone it is public, and the
    /// release context still masks a value that later completes it.
    pub fn flush_idle(&mut self) -> String {
        if self.pending.is_empty() {
            String::new()
        } else {
            self.release("", false, true)
        }
    }

    pub fn holding(&self) -> bool {
        !self.pending.is_empty()
    }

    fn release(&mut self, text: &str, end: bool, idle: bool) -> String {
        let mut buf = String::with_capacity(self.pending.len() + text.len());
        buf.push_str(&self.pending);
        buf.push_str(text);
        if self.discard.is_some() {
            let skipped = self.skip_discarded(&buf);
            buf.drain(..skipped);
            if buf.is_empty() && !end {
                self.pending.clear();
                return String::new();
            }
            self.discard = None;
        }
        let seam_start = ceil_char_boundary(&self.recent, self.recent.len().saturating_sub(16));
        let seam_end = ceil_char_boundary(&buf, 16);
        let wide = self.human_held
            || wide_re().is_match(&self.recent)
            || wide_re().is_match(&buf)
            || wide_re().is_match(&format!(
                "{}{}",
                &self.recent[seam_start..],
                &buf[..seam_end]
            ));
        let (window, closers_count) = if wide {
            let count = self.history.bytes().filter(|&b| b == b'}').count()
                + buf.bytes().filter(|&b| b == b'}').count();
            (&self.history, count)
        } else {
            let count = self.recent.bytes().filter(|&b| b == b'}').count()
                + buf.bytes().filter(|&b| b == b'}').count();
            (&self.recent, count)
        };
        let mut context = if wide {
            self.history_start.render(closers_count + 1)
        } else {
            self.recent_start.render(closers_count + 1)
        };
        context.push_str(window);
        let base = context.len();
        let mut all = context;
        all.push_str(&buf);
        let mut undecided = Undecided::default();
        let mut found = if base > 0 || may_hold_identity(&buf) {
            identity_spans(&all, Some(&mut undecided))
        } else {
            Vec::new()
        };
        found.extend(self.value_after_doubtful_key(&buf, base));
        let tail = undecided_tail(&all, 0);
        let mut hold = if end || (idle && tail.value.is_none() && !tail.keep) {
            all.len()
        } else {
            base.max(tail.start)
        };
        let open: Vec<Span> = undecided
            .open
            .into_iter()
            .filter(|s| s.start >= base)
            .collect();
        let first_open = open.iter().map(|s| s.start).min();
        self.human_held =
            !end && first_open.is_some_and(|first| all.len().saturating_sub(first) <= HOLD);
        if self.human_held
            && let Some(first) = first_open
        {
            hold = hold.min(first);
        }
        let mut masks: Vec<Span> = found.clone();
        masks.extend(open);
        if end && let Some(val_start) = tail.value {
            masks.push(Span {
                start: val_start,
                end: all.len(),
                replacement: IDENTITY_MASK.to_owned(),
                until: None,
            });
        }
        let released = &all[base..hold];
        let clipped: Vec<Span> = masks
            .into_iter()
            .filter(|s| s.end > base && s.start < hold)
            .map(|s| Span {
                start: s.start.max(base) - base,
                end: s.end.min(hold) - base,
                replacement: s.replacement,
                until: s.until,
            })
            .collect();
        let out = splice(released, clipped);
        if !end
            && hold == all.len()
            && let Some(running) = found
                .iter()
                .find(|s| s.end == all.len() && s.replacement == IDENTITY_MASK)
        {
            let body = &all[running.start..];
            if let Some(quote) = running.until {
                self.discard = Some(DiscardState::Quoted {
                    quote,
                    escaped: trailing_odd_backslash(body),
                });
            } else {
                // A JSON escape such as \u0074vk1: hides the prefix in the raw text; match it
                // against the normalized view of the leading bytes instead.
                let prefix_end = ceil_char_boundary(body, 32);
                let normalized = normalize(&body[..prefix_end]).view;
                let prefix = normalized
                    .get(..normalized.len().min(5))
                    .unwrap_or(normalized.as_str())
                    .to_ascii_lowercase();
                if prefix.starts_with("tvk1:") {
                    self.discard = Some(DiscardState::Token { tvk: true });
                } else if prefix.starts_with("age-") {
                    self.discard = Some(DiscardState::Token { tvk: false });
                }
            }
        }
        if hold == all.len()
            && let Some(awaiting) = undecided.awaiting
        {
            self.awaiting = Some(awaiting);
        }
        let released_owned = released.to_owned();
        self.pending = all[hold..].to_owned();
        self.remember(&released_owned);
        out
    }

    fn skip_discarded(&mut self, buf: &str) -> usize {
        let Some(discard) = self.discard.as_mut() else {
            return 0;
        };
        match discard {
            DiscardState::Token { tvk } => {
                let is_tok =
                    |b: u8| b.is_ascii_alphanumeric() || (*tvk && matches!(b, b'_' | b'=' | b'-'));
                buf.bytes().take_while(|&b| is_tok(b)).count()
            }
            DiscardState::Quoted { quote, escaped } => {
                for (i, c) in buf.char_indices() {
                    if c == '\n' || c == '\r' {
                        return i;
                    }
                    if *escaped {
                        *escaped = false;
                    } else if c == '\\' {
                        *escaped = true;
                    } else if c == *quote {
                        return i;
                    }
                }
                buf.len()
            }
        }
    }

    fn value_after_doubtful_key(&mut self, buf: &str, base: usize) -> Vec<Span> {
        let Some(mut awaiting) = self.awaiting else {
            return Vec::new();
        };
        let mut i = 0usize;
        while i < buf.len() {
            let Some(c) = buf[i..].chars().next() else {
                break;
            };
            if awaiting == Awaiting::Colon && c == ':' {
                awaiting = Awaiting::Value;
                self.awaiting = Some(Awaiting::Value);
            } else if !c.is_whitespace() {
                break;
            }
            i += c.len_utf8();
        }
        if i == buf.len() {
            return Vec::new();
        }
        let quote = buf.as_bytes()[i] as char;
        let is_value = awaiting == Awaiting::Value && (quote == '"' || quote == '\'');
        self.awaiting = None;
        if !is_value {
            return Vec::new();
        }
        vec![Span {
            start: base + i + 1,
            end: base + string_end(buf, i),
            replacement: IDENTITY_MASK.to_owned(),
            until: Some(quote),
        }]
    }

    fn remember(&mut self, released: &str) {
        if released.is_empty() {
            return;
        }
        self.history.push_str(released);
        if self.history.len() > HISTORY {
            let cut = ceil_char_boundary(&self.history, self.history.len() - HISTORY);
            self.history_start.feed(&self.history[..cut]);
            self.history.drain(..cut);
        }
        self.recent.push_str(released);
        if self.recent.len() > RELEASE_CONTEXT {
            let cut = ceil_char_boundary(&self.recent, self.recent.len() - RELEASE_CONTEXT);
            self.recent_start.feed(&self.recent[..cut]);
            self.recent.drain(..cut);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::identity_text::{is_private_field, is_secret_bytes, redact_identity_text};

    #[test]
    fn redacts_tokens_private_fields_and_human_records_across_every_chunk_cut() {
        let token = format!("tvk1:{}", "A".repeat(60));
        let age = format!("AGE-SECRET-KEY-1{}", "Q".repeat(58));
        let seed = "a".repeat(43);
        let human =
            r#"{"secretKey":"fixture-password","sealedKey":"fixture-box","kind":"human","v":1}"#;
        let human_clean =
            r#"{"secretKey":"[REDACTED]","sealedKey":"[REDACTED]","kind":"human","v":1}"#;
        let other =
            r#"{"secretKey":"fixture-password","sealedKey":"fixture-box","kind":"machine","v":1}"#;
        for (input, expected) in [
            (
                format!("prefix {token} {age} suffix"),
                "prefix [REDACTED] [REDACTED] suffix".to_owned(),
            ),
            (
                format!("signing = {seed}\n"),
                "signing = [REDACTED]\n".to_owned(),
            ),
            (human.to_owned(), human_clean.to_owned()),
            (other.to_owned(), other.to_owned()),
        ] {
            assert_eq!(redact_identity_text(&input), expected);
            for cut in 0..=input.len() {
                let mut stream = IdentityOutputStream::new();
                let mut out = stream.push(&input[..cut]);
                out.push_str(&stream.push(&input[cut..]));
                out.push_str(&stream.finish());
                assert_eq!(out, expected, "cut={cut} input={input}");
            }
        }
    }

    #[test]
    fn redacts_nested_json_escaped_strings_and_32_byte_arrays() {
        let secret = "b".repeat(43);
        let original = format!(r#"{{"z":1,"signing":"{secret}","a":2}}"#);
        let nested = format!(r#"{{"stdout":"{}"}}"#, original.replace('"', "\\\""));
        assert_eq!(
            redact_identity_text(&nested),
            nested.replace(&secret, IDENTITY_MASK)
        );
        let bytes32 = format!(
            "[{}]",
            (0..32).map(|n| n.to_string()).collect::<Vec<_>>().join(",")
        );
        let raw = format!(r#"{{"sealing_private_key":{bytes32}}}"#);
        assert_eq!(
            redact_identity_text(&raw),
            r#"{"sealing_private_key":"[REDACTED]"}"#
        );
        assert!(is_private_field("signingPrivateKey"));
        assert!(is_secret_bytes(&"f".repeat(64)));
        assert!(!is_secret_bytes(&"f".repeat(40)));
    }

    #[test]
    fn push_bytes_preserves_split_multibyte_utf8() {
        let mut stream = IdentityOutputStream::new();
        let text = "한글 signing = ".to_owned() + &"c".repeat(43) + " 끝";
        let bytes = text.as_bytes();
        let mut out = Vec::new();
        for chunk in bytes.chunks(2) {
            out.extend(stream.push_bytes(chunk));
        }
        out.extend(stream.finish_bytes());
        assert_eq!(
            String::from_utf8(out).expect("valid utf8"),
            "한글 signing = [REDACTED] 끝"
        );
    }
}
