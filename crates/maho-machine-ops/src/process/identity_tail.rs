//! Undecided-tail boundary computation for streaming identity redaction
//! (senpi `process/identity-tail.ts`, senpi#7528).

use std::sync::OnceLock;

use regex::Regex;

use super::identity_text::{MAX_GAP, NAME_PATTERN, is_word_char, normalize};

const TAIL: usize = 1024;
const NAMES: &[&str] = &[
    "signing",
    "sealing",
    "signing_private_key",
    "sealing_private_key",
    "signingprivatekey",
    "sealingprivatekey",
];
const HUMAN_KEYS: &[&str] = &["secretKey", "sealedKey"];

fn private_tail_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let pattern = format!(
            r#"(?i){NAME_PATTERN}(["']?\s{{0,{MAX_GAP}}}[:=\t]?\s{{0,{MAX_GAP}}}["']?)([a-z0-9+/_=-]{{1,128}}|\[[0-9,\s]{{0,1024}})?$"#
        );
        Regex::new(&pattern).expect("valid private tail regex")
    })
}

fn token_tail_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:tvk1:[a-z0-9_=-]|age-secret-key-1[a-z0-9])[a-z0-9_=-]*$")
            .expect("valid token tail regex")
    })
}

fn escape_tail_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\\+(?:u[0-9a-f]{0,4})?$").expect("valid escape tail regex"))
}

fn human_key_partial_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"["']([A-Za-z]{0,9})$"#).expect("valid human key partial regex"))
}

pub(crate) fn ceil_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

fn human_key_tail(text: &str, floor: usize) -> Option<usize> {
    let from = ceil_char_boundary(text, text.len().saturating_sub(128).max(floor));
    let norm = normalize(&text[from..]);
    let caps = human_key_partial_re().captures(&norm.view)?;
    let prefix = caps.get(1)?.as_str();
    if !HUMAN_KEYS.iter().any(|k| k.starts_with(prefix)) {
        return None;
    }
    Some(from + norm.raw(caps.get(0)?.start()))
}

#[derive(Clone, Copy, Debug)]
pub struct TailDecision {
    pub start: usize,
    pub value: Option<usize>,
    pub keep: bool,
}

/// Where the undecided tail of `text` starts: a partial escape, a token prefix, a private
/// name with its separator and an unterminated value, or a partial human-record key.
pub fn undecided_tail(text: &str, floor: usize) -> TailDecision {
    let mut from = ceil_char_boundary(text, text.len().saturating_sub(TAIL).max(floor));
    let bytes = text.as_bytes();
    while from > floor && bytes[from - 1] == b'\\' {
        from -= 1;
    }
    let tail = &text[from..];
    let norm = normalize(tail);
    let raw = |v: usize| from + norm.raw(v);
    let mut start = text.len();
    let mut value = None;
    let escape = escape_tail_re().find(tail);
    if let Some(m) = escape {
        start = from + m.start();
    }
    let human_key = human_key_tail(text, floor);
    if let Some(pos) = human_key {
        start = start.min(pos);
    }
    let keep = human_key.is_some() || escape.is_some();
    if escape.is_none() && token_tail_re().is_match(&norm.view) {
        return TailDecision { start, value, keep };
    }
    let lower_from = ceil_char_boundary(&norm.view, norm.view.len().saturating_sub(24));
    let suffix = &norm.view[lower_from..];
    for (rel, _) in suffix.char_indices() {
        let view_pos = lower_from + rel;
        let rest = norm.view[view_pos..].to_ascii_lowercase();
        let boundary = !norm.view[..view_pos]
            .chars()
            .next_back()
            .is_some_and(is_word_char);
        let token = ["tvk1:", "age-secret-key-1"]
            .iter()
            .any(|prefix| prefix.starts_with(&rest));
        if boundary && (token || NAMES.iter().any(|prefix| prefix.starts_with(&rest))) {
            start = start.min(raw(view_pos));
            break;
        }
    }
    let mut scan = 0usize;
    while let Some(caps) = private_tail_re().captures_at(&norm.view, scan) {
        let Some(whole) = caps.get(0) else {
            break;
        };
        let boundary = !norm.view[..whole.start()]
            .chars()
            .next_back()
            .is_some_and(is_word_char);
        if !boundary {
            scan = whole.start() + 1;
            continue;
        }
        start = start.min(raw(whole.start()));
        let sep = caps.get(1).map_or("", |m| m.as_str());
        if (sep.contains(':') || sep.contains('=') || sep.contains('\t'))
            && let Some(val) = caps.get(2)
        {
            value = Some(raw(val.start()));
        }
        break;
    }
    TailDecision { start, value, keep }
}
