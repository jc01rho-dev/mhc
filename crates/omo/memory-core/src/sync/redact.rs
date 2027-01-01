//! Secret-like material scanning and credential redaction for memory boundaries.

use std::sync::LazyLock;

const MASK: &str = "***";

/// The classification of a secret-like match. No matched text is returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretPatternClass {
    AwsAccessKey,
    CredentialAssignment,
    AuthorizationHeader,
    OpenaiKey,
    VendorToken,
    PemBlock,
    SplitCredentialAssignment,
}

/// Original-input span, in UTF-16 code units like upstream JavaScript indices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecretMatch {
    pub class: SecretPatternClass,
    pub start: usize,
    pub end: usize,
}

/// Upstream pattern classes, sources and JavaScript flags, in declaration order.
///
/// The patterns are matched through the port's established `regress` UTF-16 seam
/// (`Regex::from_unicode` over UTF-16 code units, then `find_from_ucs2`), which
/// reproduces the non-`u` JavaScript semantics: `\b` is ASCII-only, `\s`
/// includes U+FEFF and excludes U+0085, and value bounds count UTF-16 code units.
pub const SECRET_PATTERN_SOURCES: [(SecretPatternClass, &str, &str); 5] = [
    (
        SecretPatternClass::AwsAccessKey,
        r"\bAKIA[0-9A-Z]{16}\b",
        "",
    ),
    (
        SecretPatternClass::CredentialAssignment,
        r##"\b(?:bearer|token|api[_-]?key|secret|password|passwd|pwd)["']?\s*[=:]\s*(?:"(?!(?:process\.env\.[A-Za-z_][A-Za-z0-9_]*|os\.environ(?:\.get\(|\[)?|env\.[A-Za-z_][A-Za-z0-9_]*|\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$[A-Za-z_][A-Za-z0-9_]*|\{\{[^}\n]*\}\}|\[(?:redacted|filtered)\]|(?:redacted|filtered)|(?:bearer|changeme|placeholder|example|none|null|undefined|true|false))")(?=[^\s<"])(?:\\[^\r\n]|[^"\\\r\n]){1,256}"|'(?!(?:process\.env\.[A-Za-z_][A-Za-z0-9_]*|os\.environ(?:\.get\(|\[)?|env\.[A-Za-z_][A-Za-z0-9_]*|\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$[A-Za-z_][A-Za-z0-9_]*|\{\{[^}\n]*\}\}|\[(?:redacted|filtered)\]|(?:redacted|filtered)|(?:bearer|changeme|placeholder|example|none|null|undefined|true|false))')(?=[^\s<'])(?:\\[^\r\n]|[^'\\\r\n]){1,256}'|["'](?!(?:process\.env\.[A-Za-z_][A-Za-z0-9_]*|os\.environ(?:\.get\(|\[)?|env\.[A-Za-z_][A-Za-z0-9_]*|\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$[A-Za-z_][A-Za-z0-9_]*|\{\{[^}\n]*\}\}|\[(?:redacted|filtered)\]|(?:redacted|filtered)|(?:bearer|changeme|placeholder|example|none|null|undefined|true|false))(?![^\s"'<>,}\])]))[^\s"'<>,}\])]{1,256}|(?!(?:process\.env\.[A-Za-z_][A-Za-z0-9_]*|os\.environ(?:\.get\(|\[)?|env\.[A-Za-z_][A-Za-z0-9_]*|\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$[A-Za-z_][A-Za-z0-9_]*|\{\{[^}\n]*\}\}|\[(?:redacted|filtered)\]|(?:redacted|filtered)|(?:bearer|changeme|placeholder|example|none|null|undefined|true|false))(?![^\s"'<>,}\])]))[^\s"'<>,}\])]{1,256})"##,
        "i",
    ),
    (
        SecretPatternClass::AuthorizationHeader,
        r#"\bAuthorization\s*:\s*Bearer\s+["']?(?!(?:process\.env\.[A-Za-z_][A-Za-z0-9_]*|os\.environ(?:\.get\(|\[)?|env\.[A-Za-z_][A-Za-z0-9_]*|\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$[A-Za-z_][A-Za-z0-9_]*|\{\{[^}\n]*\}\}|\[(?:redacted|filtered)\]|(?:redacted|filtered)|(?:bearer|changeme|placeholder|example|none|null|undefined|true|false))(?![^\s"'<>,}\])]))[^\s"'<>,}\])]{1,256}"#,
        "i",
    ),
    (
        SecretPatternClass::OpenaiKey,
        r"\bsk-(?:proj-)?[-_A-Za-z0-9]+\b",
        "",
    ),
    (
        SecretPatternClass::VendorToken,
        r"\b(?:ghp|github_pat|glpat|xox[baprs])[-_][-_A-Za-z0-9]+\b",
        "",
    ),
];

const SPLIT_CREDENTIAL_ASSIGNMENT: &str = r##"(?:a\s*u\s*t\s*h\s*o\s*r\s*i\s*z\s*a\s*t\s*i\s*o\s*n|p\s*a\s*s\s*s\s*w\s*(?:o\s*r\s*)?d|s\s*e\s*c\s*r\s*e\s*t|t\s*o\s*k\s*e\s*n|a\s*p\s*i\s*[_-]?\s*k\s*e\s*y)["']?\s*[:=]\s*(?:"(?!(?:process\.env\.[A-Za-z_][A-Za-z0-9_]*|os\.environ(?:\.get\(|\[)?|env\.[A-Za-z_][A-Za-z0-9_]*|\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$[A-Za-z_][A-Za-z0-9_]*|\{\{[^}\n]*\}\}|\[(?:redacted|filtered)\]|(?:redacted|filtered)|(?:bearer|changeme|placeholder|example|none|null|undefined|true|false))")(?=[^\s<"])(?:\\[^\r\n]|[^"\\\r\n]){6,256}"|'(?!(?:process\.env\.[A-Za-z_][A-Za-z0-9_]*|os\.environ(?:\.get\(|\[)?|env\.[A-Za-z_][A-Za-z0-9_]*|\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$[A-Za-z_][A-Za-z0-9_]*|\{\{[^}\n]*\}\}|\[(?:redacted|filtered)\]|(?:redacted|filtered)|(?:bearer|changeme|placeholder|example|none|null|undefined|true|false))')(?=[^\s<'])(?:\\[^\r\n]|[^'\\\r\n]){6,256}'|["'](?!(?:process\.env\.[A-Za-z_][A-Za-z0-9_]*|os\.environ(?:\.get\(|\[)?|env\.[A-Za-z_][A-Za-z0-9_]*|\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$[A-Za-z_][A-Za-z0-9_]*|\{\{[^}\n]*\}\}|\[(?:redacted|filtered)\]|(?:redacted|filtered)|(?:bearer|changeme|placeholder|example|none|null|undefined|true|false))(?![^\s"'<>,}\])]))[^\s"'<>,}\])]{5,256}|(?!(?:process\.env\.[A-Za-z_][A-Za-z0-9_]*|os\.environ(?:\.get\(|\[)?|env\.[A-Za-z_][A-Za-z0-9_]*|\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$[A-Za-z_][A-Za-z0-9_]*|\{\{[^}\n]*\}\}|\[(?:redacted|filtered)\]|(?:redacted|filtered)|(?:bearer|changeme|placeholder|example|none|null|undefined|true|false))(?![^\s"'<>,}\])]))[^\s"'<>,}\])]{6,256})"##;

/// Compiled once. Upstream keeps a non-global and a global copy of every pattern
/// only because a JavaScript `RegExp` carries `lastIndex` state; `regress`
/// matches are stateless, so one set serves both the predicate and the replacement.
static SECRET_PATTERNS: LazyLock<Vec<regress::Regex>> = LazyLock::new(|| {
    SECRET_PATTERN_SOURCES
        .iter()
        .map(|(_, source, flags)| {
            regress::Regex::from_unicode(source.encode_utf16().map(u32::from), *flags)
                .expect("static regex literals are valid")
        })
        .collect()
});
static SPLIT_CREDENTIAL_PATTERN: LazyLock<regress::Regex> = LazyLock::new(|| {
    regress::Regex::from_unicode(
        SPLIT_CREDENTIAL_ASSIGNMENT.encode_utf16().map(u32::from),
        "i",
    )
    .expect("static split credential regex is valid")
});

/// Scan normalized shadows, returning only classes and original UTF-16 spans.
pub fn scan_secret_like_material(value: &str) -> Vec<SecretMatch> {
    let joined = normalize_secret_shadow(value, true);
    let separated = normalize_secret_shadow(value, false);
    let mut matches = Vec::new();
    let mut offset = 0;
    while let Some(block) = find_pem_block(&joined.units, offset) {
        if let Some(span) =
            joined.original_match(SecretPatternClass::PemBlock, block.start, block.end)
        {
            matches.push(span);
        }
        offset = block.end;
    }
    matches.extend(secret_matches(&joined));
    keep_uncovered(&mut matches, secret_matches(&separated));
    keep_uncovered(&mut matches, seam_matches(&joined));
    keep_uncovered(
        &mut matches,
        pattern_matches(
            &joined,
            SecretPatternClass::SplitCredentialAssignment,
            &SPLIT_CREDENTIAL_PATTERN,
        ),
    );
    matches.sort_by_key(|span| (span.start, span.end));
    matches
}

/// True when `value` holds secret-like material (upstream `containsSecretLikeMaterial`).
pub fn contains_secret_like_material(value: &str) -> bool {
    !scan_secret_like_material(value).is_empty()
}

/// Mask the union of every scanner span, preserving surrounding delimiters.
pub fn redact_secret_like_material(value: &str) -> String {
    let spans = merge_spans(
        scan_secret_like_material(value)
            .into_iter()
            .map(|span| (span.start, span.end))
            .collect(),
    );
    if spans.is_empty() {
        return value.to_owned();
    }
    mask_spans(value, spans, mask_span)
}

enum ShadowIndex {
    /// The shadow is the text itself: shadow unit i is original unit i.
    Identity,
    Mapped(Vec<usize>),
}

struct SecretShadow {
    units: Vec<u16>,
    index: ShadowIndex,
    seams: Vec<usize>,
}

impl SecretShadow {
    fn original_index(&self, unit: usize) -> Option<usize> {
        match &self.index {
            ShadowIndex::Identity => (unit < self.units.len()).then_some(unit),
            ShadowIndex::Mapped(map) => map.get(unit).copied(),
        }
    }

    fn original_match(
        &self,
        class: SecretPatternClass,
        start: usize,
        end: usize,
    ) -> Option<SecretMatch> {
        Some(SecretMatch {
            class,
            start: self.original_index(start)?,
            end: self.original_index(end.checked_sub(1)?)? + 1,
        })
    }
}

/// The characters a scan shadow does not copy as they are: C0 controls other than LF/TAB, NBSP, and
/// Unicode format characters. The fast-path check reads this predicate; the walk below applies the
/// same test to each character.
fn is_normalized_character(character: char) -> bool {
    let code = u32::from(character);
    (code < 0x20 && character != '\n' && character != '\t')
        || code == 0x00A0
        || is_format_character(character)
}

fn normalize_secret_shadow(value: &str, drop_format: bool) -> SecretShadow {
    // Most text holds no such character and is its own shadow, saving a walk over every character.
    if !value.chars().any(is_normalized_character) {
        return SecretShadow {
            units: value.encode_utf16().collect(),
            index: ShadowIndex::Identity,
            seams: Vec::new(),
        };
    }
    normalize_secret_shadow_mapped(value, drop_format)
}

/// The walk behind `normalize_secret_shadow`, always mapping every shadow unit to its original
/// UTF-16 index. Kept separate so tests can compare it with the identity fast path.
fn normalize_secret_shadow_mapped(value: &str, drop_format: bool) -> SecretShadow {
    let mut units = Vec::new();
    let mut map = Vec::new();
    let mut seams = Vec::new();
    let mut dropped = false;
    let mut index = 0;
    for character in value.chars() {
        let control = u32::from(character) < 0x20 && character != '\n' && character != '\t';
        let format = is_format_character(character);
        if character == '\u{00A0}' || (!drop_format && (control || format)) {
            units.push(u16::from(b' '));
            map.push(index);
        } else if (control || format) && drop_format {
            dropped = true;
        } else {
            if dropped {
                seams.push(units.len());
                dropped = false;
            }
            let mut buffer = [0; 2];
            for (offset, unit) in character.encode_utf16(&mut buffer).iter().enumerate() {
                units.push(*unit);
                map.push(index + offset);
            }
        }
        index += character.len_utf16();
    }
    SecretShadow {
        units,
        index: ShadowIndex::Mapped(map),
        seams,
    }
}

fn is_format_character(character: char) -> bool {
    // Unicode General_Category=Cf, including supplementary format/tag blocks.
    matches!(u32::from(character),
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 |
        0x08E2 | 0x180E | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 |
        0x2066..=0x206F | 0xFEFF | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD |
        0x13430..=0x1343F | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A |
        0xE0001 | 0xE0020..=0xE007F)
}

fn pattern_matches(
    shadow: &SecretShadow,
    class: SecretPatternClass,
    pattern: &regress::Regex,
) -> Vec<SecretMatch> {
    pattern
        .find_from_ucs2(&shadow.units, 0)
        .filter_map(|matched| {
            let range = matched.range();
            shadow.original_match(class, range.start, range.end)
        })
        .collect()
}

fn secret_matches(shadow: &SecretShadow) -> Vec<SecretMatch> {
    SECRET_PATTERN_SOURCES
        .iter()
        .zip(SECRET_PATTERNS.iter())
        .flat_map(|((class, _, _), pattern)| pattern_matches(shadow, *class, pattern))
        .collect()
}

fn keep_uncovered(matches: &mut Vec<SecretMatch>, candidates: Vec<SecretMatch>) {
    let mut sorted: Vec<_> = matches.iter().map(|span| (span.start, span.end)).collect();
    sorted.sort_unstable();
    let mut maximum = 0;
    for (_, end) in &mut sorted {
        maximum = maximum.max(*end);
        *end = maximum;
    }
    for candidate in candidates {
        let index = sorted.partition_point(|(start, _)| *start <= candidate.start);
        if index == 0 || sorted[index - 1].1 < candidate.end {
            matches.push(candidate);
        }
    }
}

/// Whether the seam pass may skip a start that lies inside the previous accepted match of the same
/// pattern. That is safe only when the match's end does not depend on where it starts: the pattern ends
/// in one unbounded run, so any later start inside the accepted match reaches the same run end. A
/// bounded tail (a fixed length, or a value capped at 256 characters) can end past the accepted match
/// from a later start, so its starts must all be tried (#9726).
fn seam_skips_start_inside_match(class: SecretPatternClass) -> bool {
    matches!(
        class,
        SecretPatternClass::OpenaiKey | SecretPatternClass::VendorToken
    )
}

struct SeamPattern {
    sticky: regress::Regex,
    whole: regress::Regex,
    boundary: regress::Regex,
    trailing: bool,
    skips_starts_inside_match: bool,
}

static SEAM_PATTERNS: LazyLock<Vec<SeamPattern>> = LazyLock::new(|| {
    SECRET_PATTERN_SOURCES
        .iter()
        .map(|(class, source, flags)| {
            let trailing = source.ends_with(r"\b");
            let body = &source[2..source.len() - if trailing { 2 } else { 0 }];
            let compile = |source: &str| {
                regress::Regex::from_unicode(source.encode_utf16().map(u32::from), *flags)
                    .expect("static seam regex is valid")
            };
            SeamPattern {
                sticky: compile(&format!("^(?:{body})")),
                whole: compile(&format!("^(?:{body})$")),
                boundary: compile(&format!(r"\b{body}")),
                trailing,
                skips_starts_inside_match: seam_skips_start_inside_match(*class),
            }
        })
        .collect()
});

fn boundary_or_seam(shadow: &SecretShadow, end: usize) -> bool {
    shadow.seams.binary_search(&end).is_ok()
        || end
            .checked_sub(1)
            .and_then(|index| shadow.units.get(index))
            .is_some_and(|unit| is_ascii_word_unit(*unit))
            != shadow
                .units
                .get(end)
                .is_some_and(|unit| is_ascii_word_unit(*unit))
}

fn seam_matches(shadow: &SecretShadow) -> Vec<SecretMatch> {
    let mut found = Vec::new();
    if shadow.seams.is_empty() {
        return found;
    }
    for ((class, _, _), pattern) in SECRET_PATTERN_SOURCES.iter().zip(SEAM_PATTERNS.iter()) {
        let mut starts = shadow.seams.clone();
        if pattern.trailing {
            starts.extend(
                pattern
                    .boundary
                    .find_from_ucs2(&shadow.units, 0)
                    .map(|matched| matched.range().start),
            );
            starts.sort_unstable();
            starts.dedup();
        }
        let mut accepted_end = 0;
        for start in starts {
            if pattern.skips_starts_inside_match && start < accepted_end {
                continue;
            }
            let Some(matched) = pattern
                .sticky
                .find_from_ucs2(&shadow.units[start..], 0)
                .next()
            else {
                continue;
            };
            let mut end = start + matched.range().end;
            if pattern.trailing {
                while end > start && !boundary_or_seam(shadow, end) {
                    end -= 1;
                }
                if end == start
                    || !pattern
                        .whole
                        .find_from_ucs2(&shadow.units[start..end], 0)
                        .any(|matched| matched.range() == (0..end - start))
                {
                    continue;
                }
            }
            if shadow.seams.binary_search(&start).is_err()
                && shadow.seams.binary_search(&end).is_err()
            {
                continue;
            }
            if let Some(span) = shadow.original_match(*class, start, end) {
                found.push(span);
                accepted_end = end;
            }
        }
    }
    found
}

fn is_ascii_word_unit(unit: u16) -> bool {
    (unit >= b'a' as u16 && unit <= b'z' as u16)
        || (unit >= b'A' as u16 && unit <= b'Z' as u16)
        || (unit >= b'0' as u16 && unit <= b'9' as u16)
        || unit == b'_' as u16
}

fn merge_spans(mut spans: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for span in spans {
        if let Some(last) = merged.last_mut()
            && span.0 <= last.1
        {
            last.1 = last.1.max(span.1);
        } else {
            merged.push(span);
        }
    }
    merged
}

/// A key written as a string (`apiKey": "..."`) up to the opening quote of its quoted value,
/// then that value: upstream `QUOTED_KEY_QUOTED_VALUE = /^([^"'\r\n]*["']\s*[:=]\s*)(["'])[^\r\n]*\2$/`.
/// The backreference is the only place upstream relies on a regex capture repeating, so the
/// pattern is read here as a plain walk: the first quote or line break ends the key, the
/// separator follows optional whitespace, and the value stays on the line and ends with the same
/// quote it opened with (an interior escaped quote is just another unit).
fn quoted_key_quoted_value(units: &[u16]) -> Option<(usize, u16)> {
    let prefix_end = units
        .iter()
        .position(|unit| matches!(*unit, 0x22 | 0x27 | 0x0D | 0x0A))?;
    if matches!(units[prefix_end], 0x0D | 0x0A) {
        return None;
    }
    let value_start = (prefix_end + 1..).find(|index| {
        units
            .get(*index)
            .is_some_and(|unit| !is_js_whitespace_unit(*unit))
    })?;
    if !matches!(units[value_start], 0x3A | 0x3D) {
        return None;
    }
    let quote_end = (value_start + 1..).find(|index| {
        units
            .get(*index)
            .is_some_and(|unit| !is_js_whitespace_unit(*unit))
    })?;
    let quote = *units.get(quote_end)?;
    if !matches!(quote, 0x22 | 0x27) {
        return None;
    }
    let rest = units.get(quote_end + 1..)?;
    let closes = !rest.is_empty()
        && rest.last() == Some(&quote)
        && !rest.iter().any(|unit| matches!(*unit, 0x0D | 0x0A));
    closes.then_some((quote_end, quote))
}

/// A credential written as a quoted key and a quoted value (JSON, YAML) keeps its key, separator
/// and quotes, and only the value between the quotes is masked, so `{"apiKey":"v"}` stays
/// readable JSON (`{"apiKey":"***"}`). Anything else is masked whole (upstream `maskSpan`).
fn mask_span(units: &[u16]) -> Vec<u16> {
    let Some((quote_end, quote)) = quoted_key_quoted_value(units) else {
        return MASK.encode_utf16().collect();
    };
    // Everything before the opening quote (`key":`), then that quote once, the mask and the
    // closing quote, as upstream `maskSpan` returns `${key}${quote}${MASK}${quote}`.
    let mut masked = units[..quote_end].to_vec();
    masked.push(quote);
    masked.extend(MASK.encode_utf16());
    masked.push(quote);
    masked
}

/// Mask a span whole, whatever it holds (the SCP userinfo path only masks a name).
fn mask_whole(_units: &[u16]) -> Vec<u16> {
    MASK.encode_utf16().collect()
}

fn mask_spans(value: &str, spans: Vec<(usize, usize)>, mask: fn(&[u16]) -> Vec<u16>) -> String {
    let units: Vec<u16> = value.encode_utf16().collect();
    let mut output = Vec::new();
    let mut cursor = 0;
    for (start, end) in spans {
        output.extend_from_slice(&units[cursor..start]);
        output.extend(mask(&units[start..end]));
        cursor = end;
    }
    output.extend_from_slice(&units[cursor..]);
    String::from_utf16_lossy(&output)
}

/// The code unit span of one complete PEM block (upstream `findPemBlock`).
struct PemBlock {
    start: usize,
    end: usize,
}

const PEM_BEGIN: &str = "-----BEGIN ";
const PEM_END: &str = "-----END ";
const PEM_LABEL_MARKER: &str = "-----";
const PEM_LABEL_MAX: usize = 64;

/// Upstream `findPemBlock`: the first `-----BEGIN <label>-----` whose matching
/// `-----END <label>-----` follows, or `None`. Every offset is a UTF-16 code unit
/// index, as JavaScript's `indexOf` and `slice` are.
fn find_pem_block(value: &[u16], from: usize) -> Option<PemBlock> {
    let begin = find_ascii(value, PEM_BEGIN, from)?;
    let label_marker = find_ascii(value, PEM_LABEL_MARKER, begin + PEM_BEGIN.len())?;
    if label_marker - (begin + PEM_BEGIN.len()) > PEM_LABEL_MAX {
        return None;
    }
    let label = &value[begin + PEM_BEGIN.len()..label_marker];
    if label.is_empty() || label.iter().any(|unit| !is_pem_label_unit(*unit)) {
        return None;
    }
    let mut end_marker = find_ascii(value, PEM_END, label_marker + PEM_LABEL_MARKER.len());
    while let Some(marker) = end_marker {
        let end_label_start = marker + PEM_END.len();
        match find_ascii(value, PEM_LABEL_MARKER, end_label_start) {
            Some(end_label_end) if value[end_label_start..end_label_end] == *label => {
                return Some(PemBlock {
                    start: begin,
                    end: end_label_end + PEM_LABEL_MARKER.len(),
                });
            }
            Some(end_label_end) => {
                end_marker = find_ascii(value, PEM_END, end_label_end + PEM_LABEL_MARKER.len());
            }
            None => {
                end_marker = find_ascii(value, PEM_END, end_label_start);
            }
        }
    }
    None
}

/// The ASCII characters upstream's `/[^A-Za-z0-9 ]/` label test admits, as
/// explicit UTF-16 code unit ranges: `A-Z`, `a-z`, `0-9` and space.
fn is_pem_label_unit(unit: u16) -> bool {
    matches!(unit, 0x41..=0x5A | 0x61..=0x7A | 0x30..=0x39 | 0x20)
}

/// `value.indexOf(needle, from)` for an ASCII `needle` over UTF-16 code units.
fn find_ascii(value: &[u16], needle: &str, from: usize) -> Option<usize> {
    let needle = needle.as_bytes();
    if needle.is_empty() || from > value.len() || needle.len() > value.len() - from {
        return None;
    }
    value[from..]
        .windows(needle.len())
        .position(|window| {
            window
                .iter()
                .zip(needle)
                .all(|(unit, byte)| *unit == u16::from(*byte))
        })
        .map(|index| index + from)
}

/// The most UTF-16 code units each userinfo half may span, upstream's `{1,256}` / `{0,256}`.
const URL_USERINFO_MAX_UNITS: usize = 256;

fn ascii_unit(unit: u16) -> Option<u8> {
    u8::try_from(unit).ok().filter(u8::is_ascii)
}

fn is_scheme_unit(unit: u16) -> bool {
    ascii_unit(unit)
        .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-'))
}

fn is_scheme_first_unit(unit: u16) -> bool {
    ascii_unit(unit).is_some_and(|byte| byte.is_ascii_alphabetic())
}

/// JavaScript `\s` over one UTF-16 code unit (a non-`u` regex reads code units).
fn is_js_whitespace_unit(unit: u16) -> bool {
    matches!(
        unit,
        0x09..=0x0D | 0x20 | 0xA0 | 0x1680 | 0x2000..=0x200A | 0x2028 | 0x2029 | 0x202F | 0x205F
            | 0x3000 | 0xFEFF
    )
}

fn scheme_separator(units: &[u16], from: usize) -> Option<usize> {
    const NEEDLE: [u16; 3] = [b':' as u16, b'/' as u16, b'/' as u16];
    units
        .get(from..)?
        .windows(NEEDLE.len())
        .position(|window| window == NEEDLE)
        .map(|index| index + from)
}

/// Reads one code unit and counts it, so a test can prove the scan's work is linear.
fn counted_unit(units: &[u16], index: usize, reads: &mut usize) -> Option<u16> {
    *reads += 1;
    units.get(index).copied()
}

/// The end of the longest run from `from` (at most `URL_USERINFO_MAX_UNITS` units) that `admits`.
fn userinfo_run_end(
    units: &[u16],
    from: usize,
    reads: &mut usize,
    admits: fn(u16) -> bool,
) -> usize {
    let mut end = from;
    while end - from < URL_USERINFO_MAX_UNITS && counted_unit(units, end, reads).is_some_and(admits)
    {
        end += 1;
    }
    end
}

/// Upstream's sticky `/([^/@\s:]{1,256})(?::([^/@\s]{0,256}))?@/y` at `at`: the end of the match and
/// whether it carried a password. Neither class admits `@`, and the user class does not admit `:`,
/// so the greedy runs never need to backtrack.
fn url_userinfo_after_scheme(units: &[u16], at: usize, reads: &mut usize) -> Option<(usize, bool)> {
    let user_end = userinfo_run_end(units, at, reads, |unit| {
        !matches!(ascii_unit(unit), Some(b'/' | b'@' | b':')) && !is_js_whitespace_unit(unit)
    });
    if user_end == at {
        return None;
    }
    match counted_unit(units, user_end, reads).and_then(ascii_unit) {
        Some(b'@') => Some((user_end + 1, false)),
        Some(b':') => {
            let password_end = userinfo_run_end(units, user_end + 1, reads, |unit| {
                !matches!(ascii_unit(unit), Some(b'/' | b'@')) && !is_js_whitespace_unit(unit)
            });
            (counted_unit(units, password_end, reads).and_then(ascii_unit) == Some(b'@'))
                .then_some((password_end + 1, true))
        }
        _ => None,
    }
}

/// Mask the `user:password@` of every scheme-carrying URL (upstream `maskUrlUserinfo`, #14864).
///
/// The scheme is matched backwards from each `://` instead of by a leading `[a-z][a-z0-9+.-]*`: a
/// regex scheme can start at every letter of a long run and rescan the run each time, quadratic in
/// the run's length. The walk back stops at the previous match's end, as the global regex's resume
/// point did, and the scheme starts at the first letter of the run, which is the leftmost start the
/// regex would have tried, so the matches are the same.
pub fn mask_url_userinfo(value: &str) -> String {
    let mut reads = 0;
    mask_url_userinfo_counting(value, &mut reads)
}

fn mask_url_userinfo_counting(value: &str, reads: &mut usize) -> String {
    let units: Vec<u16> = value.encode_utf16().collect();
    let mut redacted: Vec<u16> = Vec::with_capacity(units.len());
    let mut cursor = 0;
    let mut from = 0;
    while let Some(separator) = scheme_separator(&units, from) {
        let mut start = separator;
        while start > cursor && counted_unit(&units, start - 1, reads).is_some_and(is_scheme_unit) {
            start -= 1;
        }
        while start < separator
            && !counted_unit(&units, start, reads).is_some_and(is_scheme_first_unit)
        {
            start += 1;
        }
        let userinfo = if start < separator {
            url_userinfo_after_scheme(&units, separator + 3, reads)
        } else {
            None
        };
        let Some((end, has_password)) = userinfo else {
            from = separator + 1;
            continue;
        };
        redacted.extend_from_slice(&units[cursor..separator + 3]);
        redacted.extend(MASK.encode_utf16());
        if has_password {
            redacted.push(u16::from(b':'));
            redacted.extend(MASK.encode_utf16());
        }
        redacted.push(u16::from(b'@'));
        cursor = end;
        from = cursor;
    }
    redacted.extend_from_slice(&units[cursor..]);
    String::from_utf16_lossy(&redacted)
}

static SCP_USERINFO: LazyLock<regress::Regex> = LazyLock::new(|| {
    regress::Regex::from_unicode(
        r#"(^|[\s'"(<])([^\s:/@]{1,256})@([^\s:/@]{1,256}):"#
            .encode_utf16()
            .map(u32::from),
        "",
    )
    .expect("static SCP userinfo regex is valid")
});

fn redact_scp_userinfo(input: &str) -> String {
    let units: Vec<u16> = input.encode_utf16().collect();
    let spans = SCP_USERINFO
        .find_from_ucs2(&units, 0)
        .filter_map(|matched| matched.group(2).map(|range| (range.start, range.end)))
        .collect();
    mask_spans(input, spans, mask_whole)
}

/// Mask credentials in a URL, or in free text containing URLs.
pub fn redact_url(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let step1 = if value.contains("://") {
        mask_url_userinfo(value)
    } else {
        value.to_owned()
    };
    let step2 = redact_scp_userinfo(&step1);
    redact_secret_like_material(&step2)
}

#[cfg(test)]
#[path = "redact_tests.rs"]
mod tests;

#[cfg(test)]
mod audit_regression_tests {
    use super::*;

    #[test]
    fn scanner_reports_original_utf16_span_when_key_is_obfuscated() {
        let value = "\u{1f600} to\u{e0061}ken=abcdef";
        let matches = scan_secret_like_material(value);
        assert_eq!(
            matches,
            vec![SecretMatch {
                class: SecretPatternClass::CredentialAssignment,
                start: 3,
                end: value.encode_utf16().count(),
            }]
        );
    }

    #[test]
    fn scanner_classifies_each_pattern_when_material_is_present() {
        for (value, class) in [
            ("AKIA1234567890ABCDEF", SecretPatternClass::AwsAccessKey),
            ("token=abcdef", SecretPatternClass::CredentialAssignment),
            ("sk-proj-abcdef", SecretPatternClass::OpenaiKey),
            ("github_pat_abcdef", SecretPatternClass::VendorToken),
            (
                "-----BEGIN A-----x-----END A-----",
                SecretPatternClass::PemBlock,
            ),
            (
                "t o k e n=abcdef",
                SecretPatternClass::SplitCredentialAssignment,
            ),
        ] {
            let matches = scan_secret_like_material(value);
            assert_eq!(
                matches,
                vec![SecretMatch {
                    class,
                    start: 0,
                    end: value.len()
                }]
            );
        }
    }

    #[test]
    fn scanner_keeps_overlapping_classes_when_header_contains_bearer_assignment() {
        let value = "Authorization: Bearer token=abcdef";
        let matches = scan_secret_like_material(value);
        assert_eq!(
            matches,
            vec![
                SecretMatch {
                    class: SecretPatternClass::AuthorizationHeader,
                    start: 0,
                    end: value.len()
                },
                SecretMatch {
                    class: SecretPatternClass::CredentialAssignment,
                    start: 22,
                    end: value.len()
                },
            ]
        );
    }

    #[test]
    fn masking_preserves_delimiters_when_assignments_are_embedded() {
        for (value, expected) in [
            ("see token=abcdef, next", "see ***, next"),
            (r#"{"d":"token=abcdef","n":3}"#, r#"{"d":"***","n":3}"#),
            ("<x a='password=abcdef'>", "<x a='***'>"),
            ("[token=abcdef](x)", "[***](x)"),
            ("(Authorization: Bearer abcdef)", "(***)"),
            ("[t o k e n=abcdef]", "[***]"),
        ] {
            let redacted = redact_secret_like_material(value);
            assert_eq!(redacted, expected);
        }
    }

    #[test]
    fn masking_normalizes_all_format_blocks_when_credentials_are_split() {
        for character in [
            '\u{600}',
            '\u{6dd}',
            '\u{70f}',
            '\u{890}',
            '\u{8e2}',
            '\u{180e}',
            '\u{fff9}',
            '\u{110bd}',
            '\u{110cd}',
            '\u{13430}',
            '\u{1bca0}',
            '\u{1d173}',
            '\u{e0001}',
            '\u{e007f}',
        ] {
            let value = format!("to{character}ken=abcdef");
            let redacted = redact_secret_like_material(&value);
            assert_eq!(redacted, "***");
        }
    }

    #[test]
    fn masking_retains_unassigned_character_when_it_is_not_format() {
        let value = "to\u{2065}ken=abcdef";
        let redacted = redact_secret_like_material(value);
        assert_eq!(redacted, value);
    }

    #[test]
    fn masking_recovers_hidden_boundaries_when_token_has_internal_seams() {
        for (value, expected) in [
            ("prefix\u{200b}sk-proj-ab\u{200b}cdef", "prefix\u{200b}***"),
            (
                "prefix\u{200b}AKIA1234567890ABCDEF\u{200b}suffix",
                "prefix\u{200b}***\u{200b}suffix",
            ),
            ("AKIA1234567890ABCDEF\u{200b}suffix", "***\u{200b}suffix"),
            ("prefix\u{200b}to\u{200b}ken=abcdef", "prefix\u{200b}***"),
        ] {
            let redacted = redact_secret_like_material(value);
            assert_eq!(redacted, expected);
        }
    }

    #[test]
    fn masking_includes_pem_when_other_secrets_are_present() {
        let value = "token=abcdef -----BEGIN PRIVATE KEY-----x-----END PRIVATE KEY-----";
        let redacted = redact_secret_like_material(value);
        assert_eq!(redacted, "*** ***");
    }

    #[test]
    fn masking_includes_normalized_pem_when_marker_is_obfuscated() {
        let value = "note -----BEGIN PRIV\u{200b}ATE KEY-----x-----END PRIVATE KEY----- tail";
        let redacted = redact_secret_like_material(value);
        assert_eq!(redacted, "note *** tail");
    }

    #[test]
    fn predicate_detects_material_when_only_normalized_pem_or_seam_token_exists() {
        for value in [
            "-----BEGIN PRIV\u{13430}ATE KEY-----x-----END PRIVATE KEY-----",
            "prefix\u{200b}AKIA1234567890ABCDEF\u{200b}suffix",
            "ghp_abcdef",
            "glpat_abcdef",
            "xoxb_abcdef",
        ] {
            let detected = contains_secret_like_material(value);
            assert!(detected);
        }
    }

    #[test]
    fn scp_userinfo_is_masked_when_path_has_no_slash() {
        for (value, expected) in [
            ("alice@host:repo", "***@host:repo"),
            ("alice@host:", "***@host:"),
            ("remote 'alice@host:repo'", "remote ***@host:repo'"),
            ("(alice@host:repo)", "***@host:repo)"),
            ("alice@example.com", "alice@example.com"),
            ("/alice@host:repo", "/alice@host:repo"),
        ] {
            let redacted = redact_url(value);
            assert_eq!(redacted, expected);
        }
    }

    #[test]
    fn scp_userinfo_is_not_masked_when_host_exceeds_utf16_bound() {
        let value = format!("alice@{}:repo", "a".repeat(257));
        let redacted = redact_url(&value);
        assert_eq!(redacted, value);
    }
}

#[cfg(test)]
mod reference_value_tests {
    use super::contains_secret_like_material;
    #[test]
    fn references_are_not_credentials() {
        for text in [
            "Authorization: Bearer <key>",
            "client_secret=[FILTERED]",
            r#"JSON.stringify({ password: process.env.TH_PASSWORD || "" })"#,
            "password: os.environ",
            "token: $GITHUB_TOKEN",
            "token = ${GITHUB_TOKEN}",
            "api_key: {{ api_key }}",
            "secret: REDACTED",
            "password: null",
            "token: undefined",
            "secret: example",
            "Authorization: Bearer",
            "token: process.env.GITHUB_TOKEN",
            r#"secret: os.environ["SECRET"]"#,
            "api_key: env.API_KEY",
            "token: {{ secrets.TOKEN }}",
            "Authorization: Bearer \"example\"",
            "Authorization: Bearer \"$TOKEN\"",
            "token: \"\"",
            "token: \"",
        ] {
            assert!(
                !contains_secret_like_material(text),
                "reference was detected: {text}"
            );
        }
    }
    #[test]
    fn concatenated_literals_still_match() {
        for text in [
            "password: hunter2Abrx9",
            "token=nullable-9fQ2xK7",
            "secret: exampleValue123",
            "api_key: $ecretValue9!x",
            "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.signature",
            "client_secret=abcDEF123456",
            "a p i _ k e y : hunter2Abrx9",
            "sk-proj-AbCdEf123456",
            "AKIAABCDEFGHIJKLMNOP",
            "ghp_Ab3dEf5hJ7kL9mN1pQ3rS5tU7vW9xY1zB3C5",
            "password=process.env.X||hunter2real",
            "token={{x}}realsecretvalue",
            "secret: os.environDEFAULT9xQ",
            "api_key=env.FOO.realtail9xQ",
            "token: ${FOO}realsecret",
            "token: [FILTERED]realsecret",
            // a quoted Bearer value is screened like an unquoted one
            "Authorization: Bearer \"hunter2Abrx9\"",
            "Authorization: Bearer 'hunter2Abrx9'",
        ] {
            assert!(
                contains_secret_like_material(text),
                "credential was missed: {text}"
            );
        }
    }
}

#[cfg(test)]
mod seam_skip_tests {
    use super::*;

    // #9726: the seam pass skips starts inside a previous accepted match only for the two
    // unbounded-run token classes; a bounded tail retries every start.
    #[test]
    fn seam_skip_is_only_for_the_unbounded_run_token_classes() {
        assert!(seam_skips_start_inside_match(SecretPatternClass::OpenaiKey));
        assert!(seam_skips_start_inside_match(
            SecretPatternClass::VendorToken
        ));
        for class in [
            SecretPatternClass::AwsAccessKey,
            SecretPatternClass::CredentialAssignment,
            SecretPatternClass::AuthorizationHeader,
        ] {
            assert!(!seam_skips_start_inside_match(class), "{class:?}");
        }
    }

    #[test]
    fn credential_assignment_after_a_glued_match_is_masked_whole() {
        for mid in ['\u{200b}', '\u{0}', '\u{1b}'] {
            let embedded = format!(
                "note x\u{e0020}token=abc123def456\u{e0020}password: hunt{mid}er2xyz after"
            );
            assert_eq!(
                redact_secret_like_material(&embedded),
                "note x\u{e0020}*** after",
                "{mid:?}"
            );
        }
    }

    #[test]
    fn aws_key_after_two_glued_keys_is_masked_whole() {
        for mid in ['\u{200b}', '\u{0}', '\u{1b}'] {
            let embedded =
                format!("note AKIA\u{e0020}AKIA\u{e0020}AKIAQWERTYUI{mid}OPASDFGH after");
            assert_eq!(
                redact_secret_like_material(&embedded),
                "note *** after",
                "{mid:?}"
            );
        }
    }
}

#[cfg(test)]
mod quoted_assignment_tests {
    use super::*;

    // #9982: a value opening with one quote is screened exactly like an unquoted one, reference
    // exclusion included.
    #[test]
    fn quoted_assignment_values_are_screened_like_the_hook() {
        for line in [
            r#"apiKey: "!op read example""#,
            "password: 'hunter2Abrx9'",
            "client_secret: 'abcDEF123456'",
        ] {
            assert!(contains_secret_like_material(line), "refused: {line}");
        }
        for line in [
            "token: \"example\"",
            "password: 'null'",
            "secret: \"$GITHUB_TOKEN\"",
            "client_secret: 'abcd'",
        ] {
            assert!(!contains_secret_like_material(line), "allowed: {line}");
        }
    }
}

#[cfg(test)]
mod quoted_value_tests {
    use super::*;

    // #16438: a quoted value runs to its matching closing quote, so spaces, the other quote
    // and an escaped quote stay inside the masked value.
    #[test]
    fn quoted_assignment_spans_the_whole_assignment() {
        for text in [
            "password=\"hunter2Abrx9\"",
            "api_key: 'Qx9realSecretVal'",
            "password=hunter2Abrx9",
            "secret = \"hunter two words 9x\"",
            "token: 'it\\\"s9xQ'",
        ] {
            assert_eq!(
                scan_secret_like_material(text),
                vec![SecretMatch {
                    class: SecretPatternClass::CredentialAssignment,
                    start: 0,
                    end: text.encode_utf16().count(),
                }],
                "{text}"
            );
            assert_eq!(redact_secret_like_material(text), "***", "{text}");
        }
    }

    #[test]
    fn quoted_assignment_inside_code_stops_at_the_closing_quote() {
        assert_eq!(
            redact_secret_like_material("connect({ password: \"hunter2Abrx9\", user: \"bob\" })"),
            "connect({ ***, user: \"bob\" })"
        );
    }

    #[test]
    fn quoted_key_keeps_the_key_and_masks_only_the_value() {
        let json = "{\"apiKey\":\"sk-proj-abcDEF123_456\",\"url\":\"https://example.com/x\"}";
        assert_eq!(
            redact_secret_like_material(json),
            "{\"apiKey\":\"***\",\"url\":\"https://example.com/x\"}"
        );
        let object = "{\"user\":\"bob\",\"password\":\"hunter2Abrx9\",\"n\":3}";
        assert_eq!(
            redact_secret_like_material(object),
            "{\"user\":\"bob\",\"password\":\"***\",\"n\":3}"
        );
    }

    #[test]
    fn escaped_quote_stays_inside_the_masked_value() {
        let json = r#"{"password":"abc\"SuffixExample9","user":"keepme"}"#;
        let masked = redact_secret_like_material(json);
        assert_eq!(masked, "{\"password\":\"***\",\"user\":\"keepme\"}");
        assert!(!masked.contains("SuffixExample9"));
    }

    #[test]
    fn even_backslash_run_closes_the_value_and_odd_run_does_not() {
        let even = r#"{"password":"abcdef\\","user":"keepme"}"#;
        assert_eq!(
            redact_secret_like_material(even),
            "{\"password\":\"***\",\"user\":\"keepme\"}"
        );
        let odd = r#"token = "a\\\"bcSuffix9" next"#;
        assert_eq!(redact_secret_like_material(odd), "*** next");
    }

    #[test]
    fn split_key_with_a_quoted_value_is_a_split_assignment() {
        for text in [
            "p a s s w o r d = \"hunter2Abrx9\"",
            "\"p a s s w o r d\" : \"hunter2Abrx9\"",
        ] {
            let classes: Vec<SecretPatternClass> = scan_secret_like_material(text)
                .into_iter()
                .map(|span| span.class)
                .collect();
            assert_eq!(
                classes,
                vec![SecretPatternClass::SplitCredentialAssignment],
                "{text}"
            );
        }
        assert_eq!(
            redact_secret_like_material("\"p a s s w o r d\" : \"hunter2Abrx9\""),
            "\"p a s s w o r d\" : \"***\""
        );
    }

    #[test]
    fn fast_identity_and_mapped_shadows_agree_on_text_with_non_bmp_characters() {
        let corpus = [
            "token=abcdef",
            "😀 token=abcdef",
            "😀😀😀 password=\"hunter2Abrx9\"",
            "😀 sk-proj-abc123def456 😀",
            "😀 ghp_abcdef123456 😀",
            "😀 Authorization: Bearer abcdef123456 😀",
            "😀\u{200B}token=abcdef",
            "\u{200B}😀 token=abcdef",
            "😀\u{FEFF}token=abcdef",
            "😀\u{00A0}token=abcdef",
            "😀\u{E0061}token=abcdef",
            "-----BEGIN KEY-----😀x-----END KEY-----",
            "no secrets 😀🚀",
        ];
        for value in corpus {
            for drop_format in [true, false] {
                let fast = normalize_secret_shadow(value, drop_format);
                let mapped = normalize_secret_shadow_mapped(value, drop_format);
                assert_eq!(fast.units, mapped.units, "{value}");
                assert_eq!(fast.seams, mapped.seams, "{value}");
                assert_eq!(
                    secret_matches(&fast),
                    secret_matches(&mapped),
                    "{value} drop_format={drop_format}"
                );
                assert_eq!(
                    seam_matches(&fast),
                    seam_matches(&mapped),
                    "{value} drop_format={drop_format}"
                );
                for unit in 0..fast.units.len() {
                    assert_eq!(
                        fast.original_index(unit),
                        mapped.original_index(unit),
                        "{value} unit {unit}"
                    );
                }
            }
        }
        assert_eq!(
            scan_secret_like_material("😀 token=abcdef"),
            vec![SecretMatch {
                class: SecretPatternClass::CredentialAssignment,
                start: 3,
                end: 15,
            }]
        );
        let obfuscated = "😀\u{200B}token=abcdef";
        assert_eq!(
            secret_matches(&normalize_secret_shadow(obfuscated, true)),
            secret_matches(&normalize_secret_shadow_mapped(obfuscated, true))
        );
    }

    #[test]
    fn quoted_references_and_placeholders_are_not_credentials() {
        for text in [
            "password=\"\"",
            "password: ''",
            "password: \" \"",
            "token = \"${GITHUB_TOKEN}\"",
            "api_key: '$API_KEY'",
            "secret: \"process.env.SECRET\"",
            "token: '{{ secrets.TOKEN }}'",
            "secret: \"<your-key>\"",
            "password: \"changeme\"",
            "token: 'null'",
            "secret: \"[REDACTED]\"",
            "\"password\": \"${VAR}\"",
            "\"password\": \"\"",
            "'token': '$TOKEN'",
            "\"api_key\": \"<your-key>\"",
            "\"password\": null",
            "\"secret\": \"changeme\"",
            "\"token\": \"{{ secrets.TOKEN }}\"",
        ] {
            assert!(!contains_secret_like_material(text), "{text}");
        }
        for text in [
            "token = \"${FOO}realsecret\"",
            "password: 'process.env.X||hunter2real'",
        ] {
            assert!(contains_secret_like_material(text), "{text}");
        }
    }
}
