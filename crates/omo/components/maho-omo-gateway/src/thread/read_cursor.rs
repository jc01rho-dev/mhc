//! Shared thread-read cursor codec for entry and transcript readers.
//!
//! Upstream counterpart: `packages/omo-native/bin/lib/thread-read-cursor.js`. The syntax is independent of
//! session I/O; both `reader.rs` and `paged_reader.rs` share these encodings. Base64url encoding here matches
//! Node's `Buffer.from(..., "base64url")` byte for byte, including the canonical round-trip check.

pub const THREAD_TAIL_MAX_ITEMS: usize = 200;

const CURSOR_VERSION: &str = "t1";
const OLDER_CURSOR_VERSION: &str = "t1o";
const FILE_TAIL_CURSOR_VERSION: &str = "t1t";
const FILE_SCAN_CURSOR_VERSION: &str = "t1s";
const ENTRY_CURSOR_VERSION: &str = "t3";
const WINDOW_ENTRY_CURSOR_VERSION: &str = "t4";
const RETIRED_ENTRY_CURSOR_VERSION: &str = "t2";

const BASE64URL_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryCursor {
    pub before: String,
    pub floor: String,
    pub revision: String,
    pub window: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryCursorDecode {
    Cursor(EntryCursor),
    Retired,
}

/// The direction a decoded read cursor points, which tells a live cursor from a file one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorDirection {
    Forward,
    Older,
    FileTail,
    FileScan,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptCursor {
    Forward {
        revision: String,
        offset: usize,
    },
    Older {
        revision: String,
        before: usize,
        floor: usize,
    },
    FileTail {
        revision: String,
        before: usize,
        count: usize,
    },
    /// A forward recovery walk from byte `offset`; `skip` discards the rest of an oversized line. The offset is a
    /// `u64` so sparse files larger than 4 GiB keep their position on 32-bit and 64-bit targets alike.
    FileScan {
        revision: String,
        offset: u64,
        skip: bool,
    },
}

impl TranscriptCursor {
    pub fn direction(&self) -> CursorDirection {
        match self {
            Self::Forward { .. } => CursorDirection::Forward,
            Self::Older { .. } => CursorDirection::Older,
            Self::FileTail { .. } => CursorDirection::FileTail,
            Self::FileScan { .. } => CursorDirection::FileScan,
        }
    }

    pub fn revision(&self) -> &str {
        match self {
            Self::Forward { revision, .. }
            | Self::Older { revision, .. }
            | Self::FileTail { revision, .. }
            | Self::FileScan { revision, .. } => revision,
        }
    }
}

pub fn encode_base64url(input: &[u8]) -> String {
    let mut output = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks_exact(3) {
        let triple = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        output.push(char::from(
            BASE64URL_ALPHABET[((triple >> 18) & 0x3f) as usize],
        ));
        output.push(char::from(
            BASE64URL_ALPHABET[((triple >> 12) & 0x3f) as usize],
        ));
        output.push(char::from(
            BASE64URL_ALPHABET[((triple >> 6) & 0x3f) as usize],
        ));
        output.push(char::from(BASE64URL_ALPHABET[(triple & 0x3f) as usize]));
    }
    match input.chunks_exact(3).remainder() {
        [first] => {
            let value = u32::from(*first);
            output.push(char::from(
                BASE64URL_ALPHABET[((value >> 2) & 0x3f) as usize],
            ));
            output.push(char::from(
                BASE64URL_ALPHABET[((value << 4) & 0x3f) as usize],
            ));
        }
        [first, second] => {
            let value = (u32::from(*first) << 8) | u32::from(*second);
            output.push(char::from(
                BASE64URL_ALPHABET[((value >> 10) & 0x3f) as usize],
            ));
            output.push(char::from(
                BASE64URL_ALPHABET[((value >> 4) & 0x3f) as usize],
            ));
            output.push(char::from(
                BASE64URL_ALPHABET[((value << 2) & 0x3f) as usize],
            ));
        }
        _ => {}
    }
    output
}

pub fn decode_base64url(raw: &str) -> Option<Vec<u8>> {
    if raw.is_empty() {
        return None;
    }
    let bytes = raw.as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut decoded = Vec::with_capacity(bytes.len() / 4 * 3 + 2);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for &byte in bytes {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            decoded.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    if bits > 0 && (buffer & ((1u32 << bits) - 1)) != 0 {
        return None;
    }
    if encode_base64url(&decoded).as_str() != raw {
        return None;
    }
    Some(decoded)
}

pub fn decode_base64url_utf8(raw: &str) -> Option<String> {
    String::from_utf8(decode_base64url(raw)?).ok()
}

pub fn encode_entry_cursor(cursor: &EntryCursor) -> String {
    let text = match cursor.window {
        None => format!(
            "{ENTRY_CURSOR_VERSION}\n{}\n{}\n{}",
            cursor.revision, cursor.before, cursor.floor
        ),
        Some(window) => format!(
            "{WINDOW_ENTRY_CURSOR_VERSION}\n{}\n{}\n{}\n{}",
            cursor.revision, cursor.before, cursor.floor, window
        ),
    };
    encode_base64url(text.as_bytes())
}

pub fn decode_entry_cursor(raw: &str) -> Option<EntryCursorDecode> {
    let text = decode_base64url_utf8(raw)?;
    parse_entry(&text)
}

pub fn is_entry_cursor(raw: &str) -> bool {
    decode_entry_cursor(raw).is_some()
}

pub fn encode_transcript_cursor(cursor: &TranscriptCursor) -> String {
    let text = match cursor {
        TranscriptCursor::Forward { revision, offset } => {
            format!("{CURSOR_VERSION}:{revision}:{offset}")
        }
        TranscriptCursor::Older {
            revision,
            before,
            floor,
        } => {
            format!("{OLDER_CURSOR_VERSION}:{revision}:{before}:{floor}")
        }
        TranscriptCursor::FileTail {
            revision,
            before,
            count,
        } => {
            format!("{FILE_TAIL_CURSOR_VERSION}:{revision}:{before}:{count}")
        }
        TranscriptCursor::FileScan {
            revision,
            offset,
            skip,
        } => {
            format!(
                "{FILE_SCAN_CURSOR_VERSION}:{revision}:{offset}:{}",
                if *skip { 1usize } else { 0usize }
            )
        }
    };
    encode_base64url(text.as_bytes())
}

pub fn decode_transcript_cursor(raw: &str) -> Option<TranscriptCursor> {
    let text = decode_base64url_utf8(raw)?;
    parse_transcript(&text)
}

/// The direction a raw read cursor points, or `None` when it is not a cursor this codec issued.
pub fn cursor_direction(raw: &str) -> Option<CursorDirection> {
    decode_transcript_cursor(raw).map(|cursor| cursor.direction())
}

pub fn is_read_cursor(raw: &str) -> bool {
    match decode_base64url_utf8(raw) {
        Some(text) => parse_transcript(&text).is_some() || parse_entry(&text).is_some(),
        None => false,
    }
}

fn parse_entry(text: &str) -> Option<EntryCursorDecode> {
    let parts: Vec<&str> = text.split('\n').collect();
    let version = parts.first().copied().unwrap_or("");
    let revision = parts.get(1).copied().unwrap_or("");
    let before = parts.get(2).copied().unwrap_or("");
    let floor = parts.get(3).copied().unwrap_or("");
    let window = parts.get(4).copied().unwrap_or("");
    if revision.is_empty() || before.is_empty() {
        return None;
    }
    if parts.len() == 3 && version == RETIRED_ENTRY_CURSOR_VERSION {
        return Some(EntryCursorDecode::Retired);
    }
    if floor.is_empty() {
        return None;
    }
    if parts.len() == 4 && version == ENTRY_CURSOR_VERSION {
        return Some(EntryCursorDecode::Cursor(EntryCursor {
            before: before.to_owned(),
            floor: floor.to_owned(),
            revision: revision.to_owned(),
            window: None,
        }));
    }
    if parts.len() == 5
        && version == WINDOW_ENTRY_CURSOR_VERSION
        && is_decimal_digits(window)
        && let Ok(size) = window.parse::<usize>()
        && (1..=THREAD_TAIL_MAX_ITEMS).contains(&size)
    {
        return Some(EntryCursorDecode::Cursor(EntryCursor {
            before: before.to_owned(),
            floor: floor.to_owned(),
            revision: revision.to_owned(),
            window: Some(size),
        }));
    }
    None
}

fn parse_transcript(text: &str) -> Option<TranscriptCursor> {
    let mut parts = text.split(':');
    let version = parts.next().unwrap_or("");
    let revision = parts.next().unwrap_or("");
    let positions: Vec<&str> = parts.collect();
    if !is_general_revision(revision) {
        return None;
    }
    if positions
        .iter()
        .any(|position| !is_decimal_digits(position))
    {
        return None;
    }
    let mut offsets = Vec::with_capacity(positions.len());
    for position in &positions {
        offsets.push(parse_offset(position)?);
    }
    let first = offsets.first().copied().unwrap_or(0);
    let second = offsets.get(1).copied().unwrap_or(0);
    if version == FILE_SCAN_CURSOR_VERSION
        && is_strict_revision(revision, false)
        && offsets.len() == 2
        && revision_count(revision).is_some_and(|count| (first as f64) <= count)
        && second <= 1
    {
        return Some(TranscriptCursor::FileScan {
            revision: revision.to_owned(),
            offset: first,
            skip: second == 1,
        });
    }
    if version == CURSOR_VERSION && offsets.len() == 1 {
        return usize::try_from(first)
            .ok()
            .map(|offset| TranscriptCursor::Forward {
                revision: revision.to_owned(),
                offset,
            });
    }
    if version == OLDER_CURSOR_VERSION && offsets.len() == 2 && second <= first {
        return Some(TranscriptCursor::Older {
            revision: revision.to_owned(),
            before: usize::try_from(first).ok()?,
            floor: usize::try_from(second).ok()?,
        });
    }
    if version == FILE_TAIL_CURSOR_VERSION
        && is_strict_revision(revision, true)
        && offsets.len() == 2
        && first <= second
        && (1..=THREAD_TAIL_MAX_ITEMS as u64).contains(&second)
    {
        return Some(TranscriptCursor::FileTail {
            revision: revision.to_owned(),
            before: usize::try_from(first).ok()?,
            count: usize::try_from(second).ok()?,
        });
    }
    None
}

fn is_decimal_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_lower_alphanumeric(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte.is_ascii_lowercase())
}

fn is_general_revision(revision: &str) -> bool {
    let Some((count, rest)) = revision.split_once('.') else {
        return false;
    };
    if !is_decimal_digits(count) {
        return false;
    }
    is_lower_alphanumeric(rest) || rest.strip_suffix(".m").is_some_and(is_lower_alphanumeric)
}

fn is_strict_revision(revision: &str, allow_marker: bool) -> bool {
    let Some((count, rest)) = revision.split_once('.') else {
        return false;
    };
    if !is_decimal_digits(count) {
        return false;
    }
    let hash = if allow_marker {
        rest.strip_suffix(".m").unwrap_or(rest)
    } else {
        rest
    };
    hash.len() == 64
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn parse_offset(raw: &str) -> Option<u64> {
    if !is_decimal_digits(raw) {
        return None;
    }
    let value = raw.parse::<u64>().ok()?;
    (value <= MAX_SAFE_INTEGER).then_some(value)
}

fn revision_count(revision: &str) -> Option<f64> {
    let (count, _) = revision.split_once('.')?;
    if !is_decimal_digits(count) {
        return None;
    }
    count.parse::<f64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_matches_node_without_padding_and_rejects_non_canonical_input() {
        assert_eq!(encode_base64url(b"a"), "YQ");
        assert_eq!(encode_base64url("한".as_bytes()), "7ZWc");
        assert_eq!(decode_base64url("YQ"), Some(vec![b'a']));
        assert_eq!(decode_base64url_utf8("7ZWc"), Some("한".to_owned()));
        assert_eq!(decode_base64url("YQ=="), None);
        assert_eq!(decode_base64url("YR"), None);
        assert_eq!(decode_base64url("Y+"), None);
        assert_eq!(decode_base64url(""), None);
        assert_eq!(decode_base64url("A"), None);
        assert_eq!(decode_base64url("abc="), None);
        assert_eq!(
            decode_base64url_utf8(&encode_base64url(&[0xff, 0xfe])),
            None
        );
    }

    #[test]
    fn entry_cursors_round_trip_and_match_the_node_encoding() {
        let plain = EntryCursor {
            before: "b1".to_owned(),
            floor: "f1".to_owned(),
            revision: "leaf".to_owned(),
            window: None,
        };
        let encoded = encode_entry_cursor(&plain);
        assert_eq!(encoded, "dDMKbGVhZgpiMQpmMQ");
        assert_eq!(
            decode_entry_cursor(&encoded),
            Some(EntryCursorDecode::Cursor(plain))
        );
        assert!(is_entry_cursor(&encoded));

        let windowed = EntryCursor {
            before: "b1".to_owned(),
            floor: "f1".to_owned(),
            revision: "leaf".to_owned(),
            window: Some(2),
        };
        let encoded = encode_entry_cursor(&windowed);
        assert_eq!(encoded, "dDQKbGVhZgpiMQpmMQoy");
        assert_eq!(
            decode_entry_cursor(&encoded),
            Some(EntryCursorDecode::Cursor(windowed))
        );
        assert!(is_entry_cursor(&encoded));
    }

    #[test]
    fn retired_t2_cursors_decode_as_retired_but_need_revision_and_before() {
        let retired = encode_base64url(b"t2\nleaf\nb1");
        assert_eq!(retired, "dDIKbGVhZgpiMQ");
        assert_eq!(
            decode_entry_cursor(&retired),
            Some(EntryCursorDecode::Retired)
        );
        assert!(is_entry_cursor(&retired));
        assert!(is_read_cursor(&retired));
        assert_eq!(decode_entry_cursor(&encode_base64url(b"t2\nleaf")), None);
        assert_eq!(decode_entry_cursor(&encode_base64url(b"t2\n\nb1")), None);
        assert_eq!(
            decode_entry_cursor(&encode_base64url(b"t2\nleaf\nb1\nf1")),
            None
        );
    }

    #[test]
    fn windowed_entry_cursors_accept_only_windows_from_one_to_the_tail_maximum() {
        for (window, expected) in [
            ("0", None),
            ("1", Some(1)),
            ("200", Some(200)),
            ("201", None),
            ("007", Some(7)),
            ("-1", None),
            ("abc", None),
            ("", None),
        ] {
            let raw = encode_base64url(format!("t4\nleaf\nb1\nf1\n{window}").as_bytes());
            let decoded = decode_entry_cursor(&raw);
            match expected {
                Some(expected) => {
                    assert_eq!(
                        decoded,
                        Some(EntryCursorDecode::Cursor(EntryCursor {
                            before: "b1".to_owned(),
                            floor: "f1".to_owned(),
                            revision: "leaf".to_owned(),
                            window: Some(expected),
                        }))
                    );
                }
                None => assert_eq!(decoded, None),
            }
        }
        assert_eq!(
            decode_entry_cursor(&encode_base64url(b"t3\nleaf\nb1\nf1\n2")),
            None
        );
    }

    #[test]
    fn garbage_and_non_canonical_cursors_are_not_entry_cursors() {
        for raw in ["", "!!!", "YQ==", "YR", "bm90LWEtY3Vyc29y"] {
            assert_eq!(decode_entry_cursor(raw), None);
            assert!(!is_entry_cursor(raw));
        }
    }

    #[test]
    fn transcript_cursors_round_trip_and_validate_positions() {
        let forward = TranscriptCursor::Forward {
            revision: "5.abc".to_owned(),
            offset: 3,
        };
        let raw = encode_transcript_cursor(&forward);
        assert_eq!(raw, "dDE6NS5hYmM6Mw");
        assert_eq!(decode_transcript_cursor(&raw), Some(forward.clone()));
        assert!(is_read_cursor(&raw));
        assert_eq!(forward.direction(), CursorDirection::Forward);
        assert_eq!(forward.revision(), "5.abc");
        assert_eq!(cursor_direction(&raw), Some(CursorDirection::Forward));

        let older = TranscriptCursor::Older {
            revision: "5.abc".to_owned(),
            before: 9,
            floor: 2,
        };
        let raw = encode_transcript_cursor(&older);
        assert_eq!(raw, "dDFvOjUuYWJjOjk6Mg");
        assert_eq!(decode_transcript_cursor(&raw), Some(older.clone()));
        assert!(is_read_cursor(&raw));

        let hash = "a".repeat(64);
        let tail = TranscriptCursor::FileTail {
            revision: format!("5.{hash}"),
            before: 7,
            count: 4,
        };
        let raw = encode_transcript_cursor(&tail);
        assert_eq!(decode_transcript_cursor(&raw), Some(tail.clone()));

        let scan = TranscriptCursor::FileScan {
            revision: format!("5.{hash}"),
            offset: 2,
            skip: true,
        };
        let raw = encode_transcript_cursor(&scan);
        assert_eq!(decode_transcript_cursor(&raw), Some(scan.clone()));
        assert_eq!(scan.direction(), CursorDirection::FileScan);
        assert_eq!(scan.revision(), format!("5.{hash}"));
        assert_eq!(cursor_direction(&raw), Some(CursorDirection::FileScan));
        let sparse = TranscriptCursor::FileScan {
            revision: format!("6000000000.{hash}"),
            offset: 5_368_709_120,
            skip: false,
        };
        let raw = encode_transcript_cursor(&sparse);
        assert_eq!(decode_transcript_cursor(&raw), Some(sparse.clone()));
        assert_eq!(cursor_direction(&raw), Some(CursorDirection::FileScan));

        assert_eq!(
            decode_transcript_cursor(&encode_base64url(b"t1:5.abc:")),
            None
        );
        assert_eq!(
            decode_transcript_cursor(&encode_base64url(b"t1:5.abc:1:2")),
            None
        );
        assert_eq!(
            decode_transcript_cursor(&encode_base64url(b"t1o:5.abc:2:9")),
            None
        );
        assert_eq!(
            decode_transcript_cursor(&encode_base64url(b"t1t:5.abc:7:4")),
            None
        );
        assert_eq!(
            decode_transcript_cursor(&encode_base64url(format!("t1t:5.{hash}:9:7").as_bytes())),
            None
        );
        assert_eq!(
            decode_transcript_cursor(&encode_base64url(format!("t1t:5.{hash}:1:0").as_bytes())),
            None
        );
        assert_eq!(
            decode_transcript_cursor(&encode_base64url(format!("t1t:5.{hash}:1:201").as_bytes())),
            None
        );
        assert_eq!(
            decode_transcript_cursor(&encode_base64url(format!("t1s:5.{hash}:6:1").as_bytes())),
            None
        );
        assert_eq!(
            decode_transcript_cursor(&encode_base64url(format!("t1s:5.{hash}:2:2").as_bytes())),
            None
        );
        assert_eq!(
            decode_transcript_cursor(&encode_base64url(b"t1:5.ABC:1")),
            None
        );
        assert_eq!(
            decode_transcript_cursor(&encode_base64url(b"t1:5.a.b:1")),
            None
        );
    }

    #[test]
    fn marker_suffix_is_allowed_only_where_the_contract_allows_it() {
        let hash = "a".repeat(64);
        let forward_marker = TranscriptCursor::Forward {
            revision: "5.abc.m".to_owned(),
            offset: 1,
        };
        assert_eq!(
            decode_transcript_cursor(&encode_transcript_cursor(&forward_marker)),
            Some(forward_marker.clone())
        );
        let tail_marker = TranscriptCursor::FileTail {
            revision: format!("5.{hash}.m"),
            before: 1,
            count: 1,
        };
        assert_eq!(
            decode_transcript_cursor(&encode_transcript_cursor(&tail_marker)),
            Some(tail_marker.clone())
        );
        assert_eq!(
            decode_transcript_cursor(&encode_base64url(format!("t1s:5.{hash}.m:0:0").as_bytes())),
            None
        );
        assert_eq!(
            decode_transcript_cursor(&encode_base64url(b"t1:5.m:1")),
            Some(TranscriptCursor::Forward {
                revision: "5.m".to_owned(),
                offset: 1,
            })
        );
        assert_eq!(
            decode_transcript_cursor(&encode_base64url(b"t1:5.abc.m.m:1")),
            None
        );
    }

    #[test]
    fn safe_integer_positions_are_enforced() {
        assert_eq!(
            decode_transcript_cursor(&encode_base64url(b"t1:5.abc:9007199254740992")),
            None
        );
        assert!(
            decode_transcript_cursor(&encode_base64url(b"t1:5.abc:9007199254740991")).is_some()
        );
    }

    #[test]
    fn garbage_is_not_a_read_cursor() {
        assert!(!is_read_cursor(""));
        assert!(!is_read_cursor("!!!"));
        assert!(!is_read_cursor(&encode_base64url(b"hello")));
    }
}
