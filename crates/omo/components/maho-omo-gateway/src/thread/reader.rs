//! Bounded transcript reader for `thread_read`.
//!
//! Upstream counterparts: `thread/reader.ts`, `thread/reader-file-window.ts` and `thread/read-budget.ts`. The result
//! names which source answered: a live host and the durable file are not interchangeable, so on the JSONL path
//! `source_incomplete` is true exactly when no live host holds the session. An empty file is an empty transcript,
//! never an error; only a missing file is `not_found`. A read hands back one payload plus an opaque cursor bound to the
//! transcript's revision.
//!
//! Everything is bounded: a tail read (and the pages of its window) reads the file backward from its end in fixed-size
//! chunks and stops once it holds the window, so its cost follows the window and never the file. Tail windows scan at
//! most 1 MiB, chosen before opening the file; status only stats it. Recovery cursors scan forward one bounded window
//! per call. Legacy forward pages retain the whole-file loader.

use std::io::Read;
use std::path::Path;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::contracts_results::ThreadReadSource;
use super::errors::ThreadToolFailure;
use super::operation_errors::thread_operation_failure;
pub use super::read_cursor::{
    CursorDirection, THREAD_TAIL_MAX_ITEMS, cursor_direction, decode_transcript_cursor,
    is_read_cursor,
};
use super::read_cursor::{TranscriptCursor, encode_transcript_cursor};
use super::reader_file_window::{
    FileSnapshot, FileWindowOffset, ParsedLine, WindowOutcome, file_revision, parse_line,
    read_file_window, read_range, read_recovery_page,
};

/// Default number of trailing entries a first read takes.
pub const THREAD_TAIL_DEFAULT_ITEMS: usize = 60;
pub const THREAD_READ_DEFAULT_BYTES: usize = 131_072;
pub const THREAD_READ_MAX_BYTES: usize = 1_048_576;

const READ_CHUNK_BYTES: u64 = 65_536;
const NEWLINE: u8 = b'\n';

/// Where a read comes from: the entries a live host holds (newest last), or the session's JSONL file.
pub enum ReadSource<'a> {
    Live(&'a [Value]),
    Jsonl {
        path: &'a Path,
        live_host_present: bool,
        /// A tool read pages the visible messages; a raw transcript consumer pages every entry.
        messages_view: bool,
    },
}

/// One bounded slice of a transcript.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptSlice {
    pub source: ThreadReadSource,
    pub source_incomplete: bool,
    pub items: Vec<Value>,
    pub truncated: bool,
    pub next_cursor: Option<String>,
}

/// `Start` fills the budget oldest first; `End` from the newest entry backward (a first read, which must end at the
/// latest message, #14173), still returning the entries oldest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetFrom {
    Start,
    End,
}

/// The entries a slice returns: in order until the next would pass `max_bytes`. The first entry taken always ships even
/// when it alone overruns the budget, so a page never stalls on an oversized entry.
pub fn take_within_budget(window: &[Value], max_bytes: usize, from: BudgetFrom) -> Vec<Value> {
    let mut selected: Vec<Value> = Vec::new();
    let mut encoded = 0usize;
    let ordered: Vec<&Value> = match from {
        BudgetFrom::Start => window.iter().collect(),
        BudgetFrom::End => window.iter().rev().collect(),
    };
    for entry in ordered {
        let size = serde_json::to_string(entry).map_or(0, |text| text.len());
        if !selected.is_empty() && encoded + size > max_bytes {
            break;
        }
        selected.push(entry.clone());
        encoded += size;
    }
    if from == BudgetFrom::End {
        selected.reverse();
    }
    selected
}

fn encoded_bytes_of(entries: &[Value]) -> usize {
    entries
        .iter()
        .map(|entry| serde_json::to_string(entry).map_or(0, |text| text.len()))
        .sum()
}

fn identity_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

fn base36(mut value: u32) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".to_owned();
    }
    let mut digits = Vec::new();
    while value > 0 {
        digits.push(char::from(DIGITS[(value % 36) as usize]));
        value /= 36;
    }
    digits.iter().rev().collect()
}

/// Content revision a cursor is bound to: the entry count plus an FNV-1a hash of every entry's identity (`id` and
/// `timestamp`). An append changes the count, a rewrite changes an identity, a truncation both: each invalidates the
/// cursor instead of silently re-slicing a different transcript.
pub fn revision_of(entries: &[Value]) -> String {
    let mut hash: u32 = 2_166_136_261;
    for entry in entries {
        let identity = format!(
            "{}|{}",
            identity_text(entry.get("id")),
            identity_text(entry.get("timestamp"))
        );
        for unit in identity.encode_utf16() {
            hash ^= u32::from(unit);
            hash = hash.wrapping_mul(16_777_619);
        }
    }
    format!("{}.{}", entries.len(), base36(hash))
}

/// The failure a reader returns for a cursor it did not issue.
pub fn invalid_read_cursor() -> ThreadToolFailure {
    thread_operation_failure(
        "cursor_invalid",
        "The cursor is not a cursor this reader issued.",
        "Re-read the thread without a cursor to get a fresh next_cursor, or call thread_list (tool.thread_list() in an eval cell) to confirm the thread address.",
        None,
    )
}

/// What a bounded transcript read answers: metadata only, the newest window, or a cursor page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadMode {
    Status,
    Tail,
    Page,
}

/// One bounded transcript read request. With no mode given, a cursor or `from_start` selects `Page`, matching
/// upstream `readWindow`; otherwise the read is a `Tail` read.
#[derive(Debug, Clone, Copy, Default)]
pub struct TranscriptReadOptions<'a> {
    pub mode: Option<ReadMode>,
    /// Trailing entry count for tail mode; default 60, max 200.
    pub tail_items: Option<usize>,
    /// Encoded byte budget; default 128 KiB, hard cap 1 MiB.
    pub max_bytes: Option<u64>,
    /// Opaque cursor from an earlier truncated read.
    pub cursor: Option<&'a str>,
    /// A first read from the earliest entry, continuing forward with its cursor.
    pub from_start: bool,
}

/// One bounded slice of a transcript, with the metadata a paged read reports.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptReadSlice {
    pub source: ThreadReadSource,
    pub source_incomplete: bool,
    pub mode: ReadMode,
    pub items: Vec<Value>,
    /// Entries the source holds in total; `None` when a tail read stopped before the file's start or status did not
    /// load the entries.
    pub total_items: Option<usize>,
    pub truncated: bool,
    pub next_cursor: Option<String>,
    /// UTF-8 bytes of the returned items as encoded against the budget.
    pub encoded_bytes: usize,
    /// The budget actually applied after defaulting and capping.
    pub max_bytes: usize,
    /// Unparseable or non-object JSONL lines skipped while loading.
    pub skipped_lines: usize,
}

/// A failure a transcript read chooses a code a thread operation may emit, never one only a peer or a stored receipt
/// can carry ([`crate::thread::operation_errors`]).
fn fail(
    code: &str,
    message: impl Into<String>,
    next_action: impl Into<String>,
) -> Box<ThreadToolFailure> {
    Box::new(thread_operation_failure(code, message, next_action, None))
}

fn missing_transcript(path: &Path) -> Box<ThreadToolFailure> {
    fail(
        "not_found",
        format!("No session transcript exists at {}.", path.display()),
        "Call thread_list (tool.thread_list() in an eval cell) to get a current thread value, then read that thread instead.",
    )
}

/// The one `cursor_stale` refusal (upstream `staleEntryCursor`): every reader whose cursor no longer names the same
/// entries answers it, the transcript read here and an entry page read elsewhere alike.
pub fn stale_entry_cursor() -> Box<ThreadToolFailure> {
    fail(
        "cursor_stale",
        "The transcript changed after this cursor was issued, so its position no longer names the same entries.",
        "Re-read the thread without a cursor to restart from a current revision.",
    )
}

/// A session file interleaves messages with bookkeeping (the header, model and thinking changes, names): only a
/// message entry's user, assistant or tool-result payload is transcript.
fn durable_message(entry: &Value) -> Option<Value> {
    if entry.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    let message = entry.get("message").filter(|message| message.is_object())?;
    matches!(
        message.get("role").and_then(Value::as_str),
        Some("user" | "assistant" | "toolResult")
    )
    .then(|| message.clone())
}

struct LoadedSource {
    entries: Vec<Value>,
    skipped_lines: usize,
}

/// The JSONL file's object lines; a line that is not a JSON object is skipped and counted, never fatal. An opened
/// file that cannot be read answers as an empty transcript rather than a missing one.
fn load_jsonl_file(path: &Path) -> Option<LoadedSource> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return Some(LoadedSource {
            entries: Vec::new(),
            skipped_lines: 0,
        });
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut entries = Vec::new();
    let mut skipped_lines = 0usize;
    for line in text.split('\n') {
        match parse_line(line) {
            ParsedLine::Skipped => skipped_lines += 1,
            ParsedLine::Blank => {}
            ParsedLine::Entry(entry) => entries.push(entry),
        }
    }
    Some(LoadedSource {
        entries,
        skipped_lines,
    })
}

struct LoadedTail {
    entries: Vec<Value>,
    skipped_lines: usize,
    /// The file's size when it was read: every append, truncation or rewrite of another length changes it.
    size: u64,
    /// File identity and the exact lines examined, including skipped lines.
    hash: String,
    /// Whether the read reached the file's first line, so `entries` is the whole transcript.
    whole: bool,
    snapshot: FileSnapshot,
}

fn take_tail_line(
    line: &[u8],
    hasher: &mut Sha256,
    messages_view: bool,
    newest_first: &mut Vec<Value>,
    skipped_lines: &mut usize,
) {
    hasher.update(line);
    hasher.update(b"\n");
    let text = String::from_utf8_lossy(line);
    match parse_line(&text) {
        ParsedLine::Skipped => *skipped_lines += 1,
        ParsedLine::Blank => {}
        ParsedLine::Entry(entry) => {
            // The window counts the entries the read's view keeps (#14422); every examined line is still in the hash.
            let kept = if messages_view {
                durable_message(&entry)
            } else {
                Some(entry)
            };
            if let Some(kept) = kept {
                newest_first.push(kept);
            }
        }
    }
}

/// The file's last `count` entries, read backward from its end in fixed-size chunks (#14418): the bytes read and the
/// entries parsed follow the window, never the file. Lines are split on the newline byte, which never occurs inside a
/// UTF-8 sequence, and each is decoded on its own; a line longer than a chunk is assembled once from its chunks, up to
/// the 1 MiB scan ceiling. An incomplete line at that ceiling is omitted. Only the bytes present when the read starts
/// are read, so an append racing the read is the next read's.
fn load_jsonl_tail(path: &Path, count: usize, messages_view: bool) -> WindowOutcome<LoadedTail> {
    read_file_window(
        path,
        FileWindowOffset::Tail,
        |file, snapshot, floor, size| {
            let mut hasher = Sha256::new();
            hasher.update(format!("{}:{}:", snapshot.dev, snapshot.ino).as_bytes());
            let mut newest_first: Vec<Value> = Vec::new();
            let mut skipped_lines = 0usize;
            // The bytes after the newest newline found so far that belong to a line whose start is not read yet,
            // oldest first.
            let mut pending: Vec<Vec<u8>> = Vec::new();
            let mut position = size;
            while newest_first.len() < count && position > floor {
                let span = (position - floor).min(READ_CHUNK_BYTES);
                position -= span;
                let length = usize::try_from(span).unwrap_or(0);
                let chunk = read_range(file, position, length)?;
                let mut end = length;
                while end > 0 && newest_first.len() < count {
                    let Some(newline) = chunk[..end].iter().rposition(|&byte| byte == NEWLINE)
                    else {
                        break;
                    };
                    let mut line = Vec::new();
                    line.extend_from_slice(&chunk[newline + 1..end]);
                    for part in &pending {
                        line.extend_from_slice(part);
                    }
                    take_tail_line(
                        &line,
                        &mut hasher,
                        messages_view,
                        &mut newest_first,
                        &mut skipped_lines,
                    );
                    pending.clear();
                    end = newline;
                }
                pending.insert(0, chunk[..end].to_vec());
            }
            let whole = position == 0 && newest_first.len() < count;
            if whole {
                let mut line = Vec::new();
                for part in &pending {
                    line.extend_from_slice(part);
                }
                take_tail_line(
                    &line,
                    &mut hasher,
                    messages_view,
                    &mut newest_first,
                    &mut skipped_lines,
                );
            }
            newest_first.reverse();
            let digest = hasher.finalize();
            let digest_bytes: &[u8] = digest.as_ref();
            let mut hash = String::with_capacity(64);
            for &byte in digest_bytes {
                hash.push_str(&format!("{byte:02x}"));
            }
            Ok(WindowOutcome::Ok(LoadedTail {
                entries: newest_first,
                skipped_lines,
                size,
                hash,
                whole,
                snapshot: *snapshot,
            }))
        },
    )
}

/// The revision binds the file size and identity to every examined line in the bounded window. Content, parent links
/// and malformed lines participate, so unchanged entry ids cannot hide a rewrite. Same-length edits outside the window
/// leave the cursor valid.
fn tail_revision_of(tail: &LoadedTail) -> String {
    format!("{}.{}", tail.size, tail.hash)
}

/// Read one bounded slice of a session transcript.
///
/// `status` returns metadata only, `tail` returns the newest of the last N entries that fit the budget, and `page`
/// continues from an opaque cursor: forward after the last returned entry, or, from a tail read's cursor, the older
/// entries of its window. Truncation is a budget outcome, not a failure: the payload comes back with `truncated: true`
/// and a `next_cursor`.
pub fn read_transcript_window(
    source: ReadSource<'_>,
    opts: TranscriptReadOptions<'_>,
) -> Result<TranscriptReadSlice, Box<ThreadToolFailure>> {
    let mode = opts
        .mode
        .unwrap_or(if opts.from_start || opts.cursor.is_some() {
            ReadMode::Page
        } else {
            ReadMode::Tail
        });
    let tail_items = match opts.tail_items {
        None => THREAD_TAIL_DEFAULT_ITEMS,
        Some(0) => {
            return Err(fail(
                "invalid_arguments",
                "tail_items must be a positive whole number; received 0.",
                format!(
                    "Retry with tail_items between 1 and {THREAD_TAIL_MAX_ITEMS}, or omit it to take the default {THREAD_TAIL_DEFAULT_ITEMS}."
                ),
            ));
        }
        Some(items) if items > THREAD_TAIL_MAX_ITEMS => {
            return Err(fail(
                "invalid_arguments",
                format!("tail_items {items} exceeds the {THREAD_TAIL_MAX_ITEMS}-item cap."),
                format!(
                    "Retry with tail_items at most {THREAD_TAIL_MAX_ITEMS}, then page backward with the returned cursor if you need more."
                ),
            ));
        }
        Some(items) => items,
    };
    let max_bytes = match opts.max_bytes {
        None => THREAD_READ_DEFAULT_BYTES,
        Some(0) => {
            return Err(fail(
                "invalid_arguments",
                "max_bytes must be a positive whole number; received 0.",
                "Retry with max_bytes between 1 and 1048576, or omit it to take the default 131072.",
            ));
        }
        Some(bytes) if bytes > THREAD_READ_MAX_BYTES as u64 => {
            return Err(fail(
                "message_too_large",
                format!("max_bytes {bytes} exceeds the {THREAD_READ_MAX_BYTES}-byte hard cap."),
                "Re-read with max_bytes at most 1048576 and follow next_cursor for the rest of the transcript.",
            ));
        }
        Some(bytes) => usize::try_from(bytes).unwrap_or(THREAD_READ_MAX_BYTES),
    };
    let cursor = match opts.cursor {
        None => None,
        Some(raw) => {
            Some(decode_transcript_cursor(raw).ok_or_else(|| Box::new(invalid_read_cursor()))?)
        }
    };
    let message_view = matches!(
        &source,
        ReadSource::Jsonl {
            messages_view: true,
            ..
        }
    );
    let (source_kind, source_incomplete) = match &source {
        ReadSource::Live(_) => (ThreadReadSource::LiveHost, false),
        ReadSource::Jsonl {
            live_host_present, ..
        } => (ThreadReadSource::SessionJsonl, !*live_host_present),
    };

    // A tool read pages visible messages (#14422): its window and budget count message payloads only, and its cursors
    // carry `.m`, so a raw-entry cursor never resumes a message window (or the reverse). Both views still invalidate on
    // any change to the file, bookkeeping included.
    let viewed = |entries: Vec<Value>| -> Vec<Value> {
        if message_view {
            entries
                .into_iter()
                .filter_map(|entry| durable_message(&entry))
                .collect()
        } else {
            entries
        }
    };
    let view_revision = |revision: String| -> String {
        if message_view {
            format!("{revision}.m")
        } else {
            revision
        }
    };

    // Status must never open a transcript, even when a cursor is supplied.
    if mode == ReadMode::Status {
        let mut total_items: Option<usize> = None;
        if let ReadSource::Jsonl { path, .. } = &source {
            match std::fs::metadata(path) {
                Ok(metadata) if metadata.is_file() => {
                    if metadata.len() == 0 {
                        total_items = Some(0);
                    }
                }
                _ => return Err(missing_transcript(path)),
            }
        }
        return Ok(TranscriptReadSlice {
            source: source_kind,
            source_incomplete,
            mode,
            items: Vec::new(),
            total_items,
            truncated: false,
            next_cursor: None,
            encoded_bytes: 0,
            max_bytes,
            skipped_lines: 0,
        });
    }

    if let Some(TranscriptCursor::FileScan {
        revision,
        offset,
        skip,
    }) = &cursor
    {
        let ReadSource::Jsonl { path, .. } = &source else {
            return Err(stale_entry_cursor());
        };
        let page = match read_recovery_page(path, revision, *offset, *skip, tail_items, max_bytes) {
            WindowOutcome::Ok(page) => page,
            WindowOutcome::Missing => return Err(missing_transcript(path)),
            WindowOutcome::Changed => return Err(stale_entry_cursor()),
        };
        return Ok(TranscriptReadSlice {
            source: source_kind,
            source_incomplete,
            mode,
            items: viewed(page.items),
            total_items: None,
            truncated: page.next_offset.is_some(),
            next_cursor: page.next_offset.map(|offset| {
                encode_transcript_cursor(&TranscriptCursor::FileScan {
                    revision: revision.clone(),
                    offset,
                    skip: page.next_skip,
                })
            }),
            encoded_bytes: page.encoded_bytes,
            max_bytes,
            skipped_lines: page.skipped_lines,
        });
    }

    // A session file's tail window, or a page of one, reads only the window from the file's end (#14418).
    let file_tail = match &cursor {
        Some(TranscriptCursor::FileTail {
            revision,
            before,
            count,
        }) => Some((revision, *before, *count)),
        _ => None,
    };
    if matches!(&source, ReadSource::Jsonl { .. })
        && (mode == ReadMode::Tail || file_tail.is_some())
    {
        let ReadSource::Jsonl { path, .. } = &source else {
            return Err(Box::new(invalid_read_cursor()));
        };
        let count = file_tail.map_or(tail_items, |(_, _, count)| count);
        let tail = match load_jsonl_tail(path, count, message_view) {
            WindowOutcome::Ok(tail) => tail,
            WindowOutcome::Missing => return Err(missing_transcript(path)),
            WindowOutcome::Changed => return Err(stale_entry_cursor()),
        };
        let revision = view_revision(tail_revision_of(&tail));
        if let Some((cursor_revision, before, _)) = file_tail
            && (cursor_revision != &revision || before > tail.entries.len())
        {
            return Err(stale_entry_cursor());
        }
        let has_message = if message_view {
            !tail.entries.is_empty()
        } else {
            tail.entries
                .iter()
                .any(|entry| durable_message(entry).is_some())
        };
        if tail.size > THREAD_READ_MAX_BYTES as u64 && !has_message {
            return Err(Box::new(thread_operation_failure(
                "message_too_large",
                "No complete transcript message was found in the 1 MiB tail scan window.",
                "In an eval cell, call tool.thread_read({ thread: thread, cursor: error.details.next_cursor }) with the same thread, then follow next_cursor until absent.",
                Some(serde_json::json!({
                    "next_cursor": encode_transcript_cursor(&TranscriptCursor::FileScan {
                        revision: file_revision(&tail.snapshot),
                        offset: 0,
                        skip: false,
                    }),
                })),
            )));
        }
        let end = file_tail.map_or(tail.entries.len(), |(_, before, _)| before);
        let end = end.min(tail.entries.len());
        let selected = take_within_budget(&tail.entries[..end], max_bytes, BudgetFrom::End);
        let encoded_bytes = encoded_bytes_of(&selected);
        let start = end - selected.len();
        let truncated = start > 0;
        let next_cursor = truncated.then(|| {
            encode_transcript_cursor(&TranscriptCursor::FileTail {
                revision,
                before: start,
                count,
            })
        });
        return Ok(TranscriptReadSlice {
            source: source_kind,
            source_incomplete,
            mode,
            items: selected,
            total_items: tail.whole.then_some(tail.entries.len()),
            truncated,
            next_cursor,
            encoded_bytes,
            max_bytes,
            skipped_lines: tail.skipped_lines,
        });
    }
    if file_tail.is_some() {
        return Err(stale_entry_cursor());
    }

    let (loaded_entries, skipped_lines, read_source_kind, read_source_incomplete) = match &source {
        ReadSource::Live(entries) => (entries.to_vec(), 0usize, ThreadReadSource::LiveHost, false),
        ReadSource::Jsonl {
            path,
            live_host_present,
            ..
        } => match load_jsonl_file(path) {
            Some(loaded) => (
                loaded.entries,
                loaded.skipped_lines,
                ThreadReadSource::SessionJsonl,
                !*live_host_present,
            ),
            None => return Err(missing_transcript(path)),
        },
    };
    let revision = view_revision(revision_of(&loaded_entries));
    if cursor
        .as_ref()
        .is_some_and(|cursor| cursor.revision() != revision)
    {
        return Err(stale_entry_cursor());
    }
    let entries = viewed(loaded_entries);
    let page_older =
        mode == ReadMode::Page && matches!(&cursor, Some(TranscriptCursor::Older { .. }));
    if mode == ReadMode::Page && !page_older {
        let start = match &cursor {
            Some(TranscriptCursor::Forward { offset, .. }) => (*offset).min(entries.len()),
            _ => 0,
        };
        let selected = take_within_budget(&entries[start..], max_bytes, BudgetFrom::Start);
        let encoded_bytes = encoded_bytes_of(&selected);
        let next_offset = start + selected.len();
        let truncated = next_offset < entries.len();
        let next_cursor = truncated.then(|| {
            encode_transcript_cursor(&TranscriptCursor::Forward {
                revision: revision.clone(),
                offset: next_offset,
            })
        });
        return Ok(TranscriptReadSlice {
            source: read_source_kind,
            source_incomplete: read_source_incomplete,
            mode,
            items: selected,
            total_items: Some(entries.len()),
            truncated,
            next_cursor,
            encoded_bytes,
            max_bytes,
            skipped_lines,
        });
    }
    let (floor, end) = match (&cursor, mode) {
        (Some(TranscriptCursor::Older { before, floor, .. }), ReadMode::Page) => {
            (*floor, (*before).min(entries.len()))
        }
        _ => (entries.len().saturating_sub(tail_items), entries.len()),
    };
    let floor = floor.min(end);
    let selected = take_within_budget(&entries[floor..end], max_bytes, BudgetFrom::End);
    let encoded_bytes = encoded_bytes_of(&selected);
    let start = end - selected.len();
    let truncated = start > floor;
    let next_cursor = truncated.then(|| {
        encode_transcript_cursor(&TranscriptCursor::Older {
            revision: revision.clone(),
            before: start,
            floor,
        })
    });
    Ok(TranscriptReadSlice {
        source: read_source_kind,
        source_incomplete: read_source_incomplete,
        mode,
        items: selected,
        total_items: Some(entries.len()),
        truncated,
        next_cursor,
        encoded_bytes,
        max_bytes,
        skipped_lines,
    })
}

/// Reads one bounded slice. Without a cursor it is a tail read: the newest of the last 60 entries that fit the budget.
/// With a cursor it pages: forward after the last returned entry, or, from a tail read's cursor, the older entries of
/// its window. Truncation is a budget outcome, not a failure: `truncated` with a `next_cursor`.
pub fn read_transcript(
    source: ReadSource<'_>,
    max_bytes: Option<u64>,
    cursor: Option<&str>,
) -> Result<TranscriptSlice, Box<ThreadToolFailure>> {
    let slice = read_transcript_window(
        source,
        TranscriptReadOptions {
            max_bytes,
            cursor,
            ..TranscriptReadOptions::default()
        },
    )?;
    Ok(TranscriptSlice {
        source: slice.source,
        source_incomplete: slice.source_incomplete,
        items: slice.items,
        truncated: slice.truncated,
        next_cursor: slice.next_cursor,
    })
}

#[cfg(test)]
mod tests {
    use super::super::read_cursor::{TranscriptCursor, encode_base64url, encode_transcript_cursor};
    use super::*;
    use serde_json::json;

    fn entries(count: usize) -> Vec<Value> {
        (0..count)
            .map(|index| json!({ "id": format!("e{index}"), "role": "user", "content": "x".repeat(10) }))
            .collect()
    }

    fn message_line(index: usize) -> String {
        json!({
            "type": "message",
            "id": format!("e{index}"),
            "message": { "role": "user", "content": format!("message {index}") },
        })
        .to_string()
    }

    fn write_lines(path: &Path, lines: &[String]) {
        let mut content = lines.join("\n");
        if !lines.is_empty() {
            content.push('\n');
        }
        std::fs::write(path, content).expect("write session file");
    }

    #[test]
    fn a_first_read_ends_at_the_newest_entry_and_pages_older_ones() {
        let transcript = entries(5);
        let one = serde_json::to_string(&transcript[0]).map_or(0, |text| text.len()) as u64;
        let first = read_transcript(ReadSource::Live(&transcript), Some(one * 2), None)
            .expect("first read");
        assert_eq!(first.items, transcript[3..5].to_vec());
        assert!(first.truncated);
        let cursor = first.next_cursor.expect("cursor");
        let older = read_transcript(ReadSource::Live(&transcript), Some(one * 2), Some(&cursor))
            .expect("older page");
        assert_eq!(older.items, transcript[1..3].to_vec());
        let last = read_transcript(
            ReadSource::Live(&transcript),
            Some(one * 2),
            older.next_cursor.as_deref(),
        )
        .expect("last page");
        assert_eq!(last.items, transcript[0..1].to_vec());
        assert!(!last.truncated);
        assert_eq!(last.next_cursor, None);
    }

    #[test]
    fn a_cursor_over_a_changed_transcript_is_stale_and_a_foreign_one_invalid() {
        let transcript = entries(3);
        let first = read_transcript(ReadSource::Live(&transcript), Some(1), None).expect("read");
        let cursor = first.next_cursor.expect("cursor");
        let grown = entries(4);
        let stale =
            read_transcript(ReadSource::Live(&grown), Some(1), Some(&cursor)).expect_err("stale");
        assert_eq!(stale, stale_entry_cursor());
        let invalid =
            read_transcript(ReadSource::Live(&grown), None, Some("zz")).expect_err("invalid");
        assert_eq!(invalid.code.as_str(), "cursor_invalid");
    }

    #[test]
    fn the_budget_is_bounded_and_the_jsonl_source_says_it_may_lag() {
        let too_large = read_transcript(ReadSource::Live(&[]), Some(2_000_000), None)
            .expect_err("over the cap");
        assert_eq!(too_large.code.as_str(), "message_too_large");
        let missing = read_transcript(
            ReadSource::Jsonl {
                path: Path::new("/nonexistent/maho-thread-reader.jsonl"),
                live_host_present: false,
                messages_view: false,
            },
            None,
            None,
        )
        .expect_err("missing file");
        assert_eq!(missing.code.as_str(), "not_found");
    }

    #[test]
    fn a_messages_view_pages_only_visible_messages_and_refuses_a_raw_entry_cursor() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("session.jsonl");
        let mut lines = vec![json!({ "type": "session", "id": "dur-1", "cwd": "/work" })];
        for index in 0..70 {
            lines.push(json!({ "type": "model_change", "id": format!("m{index}") }));
            lines.push(json!({
                "type": "message",
                "id": format!("u{index}"),
                "message": { "role": "user", "content": format!("message {index}") },
            }));
        }
        let content = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&path, content).expect("write");
        let jsonl = |messages_view: bool| ReadSource::Jsonl {
            path: &path,
            live_host_present: false,
            messages_view,
        };
        let messages = read_transcript(jsonl(true), None, None).expect("messages view");
        assert_eq!(messages.items.len(), THREAD_TAIL_DEFAULT_ITEMS);
        assert!(
            messages
                .items
                .iter()
                .all(|item| item.get("role").and_then(Value::as_str) == Some("user"))
        );
        assert_eq!(
            messages.items.last().and_then(|item| item.get("content")),
            Some(&json!("message 69"))
        );
        let raw = read_transcript(jsonl(false), Some(1), None).expect("raw view");
        let raw_cursor = raw.next_cursor.expect("raw cursor");
        let refused = read_transcript(jsonl(true), Some(1), Some(&raw_cursor)).expect_err("stale");
        assert_eq!(refused.code.as_str(), "cursor_stale");
        let paged = read_transcript(jsonl(true), Some(1), None).expect("one message");
        let cursor = paged.next_cursor.expect("messages cursor");
        let older = read_transcript(jsonl(true), Some(1), Some(&cursor)).expect("older message");
        assert_eq!(
            older.items.first().and_then(|item| item.get("content")),
            Some(&json!("message 68"))
        );
    }

    #[test]
    fn a_tail_read_pages_older_entries_with_file_tail_cursors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tail-cursor.jsonl");
        let lines: Vec<String> = (0..5).map(message_line).collect();
        write_lines(&path, &lines);
        let jsonl = || ReadSource::Jsonl {
            path: &path,
            live_host_present: false,
            messages_view: false,
        };
        let first = read_transcript_window(
            jsonl(),
            TranscriptReadOptions {
                max_bytes: Some(1),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("tail read");
        assert_eq!(first.mode, ReadMode::Tail);
        assert_eq!(first.source, ThreadReadSource::SessionJsonl);
        assert!(first.source_incomplete);
        assert_eq!(first.total_items, Some(5));
        assert_eq!(first.items.len(), 1);
        assert_eq!(first.items[0].get("id").and_then(Value::as_str), Some("e4"));
        assert!(first.truncated);
        let cursor = first.next_cursor.expect("tail cursor");
        assert_eq!(cursor_direction(&cursor), Some(CursorDirection::FileTail));
        let mut seen_ids: Vec<String> = first
            .items
            .iter()
            .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        let mut next = Some(cursor);
        let mut pages = 0usize;
        while let Some(raw) = next {
            pages += 1;
            assert!(pages < 10, "tail paging must terminate");
            let page = read_transcript_window(
                jsonl(),
                TranscriptReadOptions {
                    max_bytes: Some(1),
                    cursor: Some(&raw),
                    ..TranscriptReadOptions::default()
                },
            )
            .expect("tail page");
            assert_eq!(page.mode, ReadMode::Page);
            assert_eq!(page.total_items, Some(5));
            assert_eq!(page.truncated, page.next_cursor.is_some());
            if let Some(cursor) = &page.next_cursor {
                assert_eq!(cursor_direction(cursor), Some(CursorDirection::FileTail));
            }
            seen_ids.extend(
                page.items
                    .iter()
                    .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_owned)),
            );
            next = page.next_cursor;
        }
        assert_eq!(seen_ids, vec!["e4", "e3", "e2", "e1", "e0"]);
    }

    #[test]
    fn an_oversized_tail_returns_a_file_scan_cursor_and_recovery_skips_the_huge_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("oversized.jsonl");
        let before = json!({
            "type": "message",
            "id": "before",
            "message": { "role": "user", "content": "before" },
        })
        .to_string();
        let huge = json!({
            "type": "message",
            "id": "huge",
            "message": { "role": "user", "content": "x".repeat(1_500_000) },
        })
        .to_string();
        let after = json!({
            "type": "message",
            "id": "after",
            "message": { "role": "user", "content": "after" },
        })
        .to_string();
        let padding = " ".repeat(1_100_000);
        std::fs::write(&path, [before, huge, after, padding].join("\n"))
            .expect("write oversized session");
        let jsonl = || ReadSource::Jsonl {
            path: &path,
            live_host_present: false,
            messages_view: true,
        };
        let failed = read_transcript_window(jsonl(), TranscriptReadOptions::default())
            .expect_err("no message in the tail window");
        assert_eq!(failed.code.as_str(), "message_too_large");
        assert_eq!(
            failed.next_action,
            "In an eval cell, call tool.thread_read({ thread: thread, cursor: error.details.next_cursor }) with the same thread, then follow next_cursor until absent."
        );
        let first_cursor = failed
            .details
            .as_ref()
            .and_then(|details| details.get("next_cursor"))
            .and_then(Value::as_str)
            .expect("recovery cursor")
            .to_owned();
        assert_eq!(
            cursor_direction(&first_cursor),
            Some(CursorDirection::FileScan)
        );
        let mut contents: Vec<String> = Vec::new();
        let mut seen: Vec<String> = vec![first_cursor.clone()];
        let mut cursor = Some(first_cursor.clone());
        while let Some(raw) = cursor {
            let page = read_transcript_window(
                jsonl(),
                TranscriptReadOptions {
                    max_bytes: Some(512),
                    cursor: Some(&raw),
                    ..TranscriptReadOptions::default()
                },
            )
            .expect("recovery page");
            assert_eq!(page.mode, ReadMode::Page);
            assert_eq!(page.source, ThreadReadSource::SessionJsonl);
            assert_eq!(page.total_items, None);
            assert!(page.encoded_bytes <= 512);
            assert_eq!(page.truncated, page.next_cursor.is_some());
            for item in &page.items {
                if let Some(content) = item.get("content").and_then(Value::as_str) {
                    contents.push(content.to_owned());
                }
            }
            cursor = page.next_cursor;
            if let Some(next) = &cursor {
                assert!(!seen.contains(next), "recovery must never repeat a cursor");
                seen.push(next.clone());
                assert!(seen.len() < 10, "recovery must terminate");
            }
        }
        assert_eq!(contents, vec!["before".to_owned(), "after".to_owned()]);
        let appended = format!(
            "{}\n{}",
            std::fs::read_to_string(&path).expect("read session"),
            message_line(9)
        );
        std::fs::write(&path, appended).expect("append message");
        let stale = read_transcript_window(
            jsonl(),
            TranscriptReadOptions {
                cursor: Some(&first_cursor),
                ..TranscriptReadOptions::default()
            },
        )
        .expect_err("appended file makes the recovery cursor stale");
        assert_eq!(stale.code.as_str(), "cursor_stale");
    }

    #[test]
    fn cursor_directions_are_named_and_malformed_cursors_are_invalid() {
        let sha = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let cases = [
            ("t1:3.abc:1".to_owned(), Some(CursorDirection::Forward)),
            ("t1o:3.abc:4:2".to_owned(), Some(CursorDirection::Older)),
            (format!("t1t:3.{sha}:1:60"), Some(CursorDirection::FileTail)),
            (
                format!("t1s:100.{sha}:0:0"),
                Some(CursorDirection::FileScan),
            ),
        ];
        for (text, expected) in cases {
            let encoded = encode_base64url(text.as_bytes());
            assert_eq!(cursor_direction(&encoded), expected, "{text}");
            assert!(is_read_cursor(&encoded), "{text}");
        }
        let mut padded = encode_base64url(b"t1:3.abc:1");
        padded.push('=');
        let malformed = [
            String::new(),
            "zz".to_owned(),
            padded,
            encode_base64url(b"t2:3.abc:1"),
            encode_base64url(b"t1:3.abc"),
            encode_base64url(b"t1:3.abc:1:2"),
            encode_base64url(b"t1:3.abc:"),
            encode_base64url(b"t1:3.Abc:1"),
            encode_base64url(b"t1:3.abc:9007199254740993"),
            encode_base64url(b"t1o:3.abc:1:2"),
            encode_base64url(b"t1t:123.abc:1:2"),
            encode_base64url(format!("t1t:3.{sha}:2:1").as_bytes()),
            encode_base64url(format!("t1t:3.{sha}:1:201").as_bytes()),
            encode_base64url(format!("t1s:101.{sha}:102:0").as_bytes()),
            encode_base64url(format!("t1s:3.{sha}:0:2").as_bytes()),
            encode_base64url(format!("t1s:3.{sha}.m:0:0").as_bytes()),
        ];
        for raw in malformed {
            assert_eq!(cursor_direction(&raw), None, "{raw}");
            assert!(!is_read_cursor(&raw), "{raw}");
        }
    }

    #[test]
    fn a_malformed_cursor_is_invalid_and_a_moved_file_makes_a_tail_cursor_stale() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("stale.jsonl");
        let lines: Vec<String> = (0..3).map(message_line).collect();
        write_lines(&path, &lines);
        let jsonl = || ReadSource::Jsonl {
            path: &path,
            live_host_present: false,
            messages_view: false,
        };
        let first = read_transcript_window(
            jsonl(),
            TranscriptReadOptions {
                max_bytes: Some(1),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("tail read");
        let cursor = first.next_cursor.expect("tail cursor");
        assert_eq!(cursor_direction(&cursor), Some(CursorDirection::FileTail));
        let live_stale = read_transcript_window(
            ReadSource::Live(&[]),
            TranscriptReadOptions {
                cursor: Some(&cursor),
                ..TranscriptReadOptions::default()
            },
        )
        .expect_err("a live read rejects a file cursor");
        assert_eq!(live_stale.code.as_str(), "cursor_stale");
        let grown = format!("{}\n{}\n", lines.join("\n"), message_line(3));
        std::fs::write(&path, grown).expect("append message");
        let stale = read_transcript_window(
            jsonl(),
            TranscriptReadOptions {
                cursor: Some(&cursor),
                ..TranscriptReadOptions::default()
            },
        )
        .expect_err("appended file makes the cursor stale");
        assert_eq!(stale.code.as_str(), "cursor_stale");
        let invalid = read_transcript_window(
            jsonl(),
            TranscriptReadOptions {
                cursor: Some("zz"),
                ..TranscriptReadOptions::default()
            },
        )
        .expect_err("malformed cursor");
        assert_eq!(invalid.code.as_str(), "cursor_invalid");
    }

    #[test]
    fn malformed_non_object_and_non_utf8_lines_are_skipped_and_counted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("skipped.jsonl");
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(message_line(0).as_bytes());
        bytes.push(b'\n');
        bytes.extend_from_slice(b"not json\n[1,2,3]\n42\n\xff\xfe\n   \n");
        bytes.extend_from_slice(message_line(1).as_bytes());
        bytes.push(b'\n');
        std::fs::write(&path, &bytes).expect("write session");
        let jsonl = || ReadSource::Jsonl {
            path: &path,
            live_host_present: false,
            messages_view: false,
        };
        let tail = read_transcript_window(jsonl(), TranscriptReadOptions::default()).expect("tail");
        assert_eq!(tail.skipped_lines, 4);
        assert_eq!(tail.total_items, Some(2));
        let ids: Vec<&str> = tail
            .items
            .iter()
            .filter_map(|item| item.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(ids, vec!["e0", "e1"]);
        let page = read_transcript_window(
            jsonl(),
            TranscriptReadOptions {
                mode: Some(ReadMode::Page),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("page");
        assert_eq!(page.skipped_lines, 4);
        assert_eq!(page.total_items, Some(2));
    }

    #[test]
    fn status_reports_metadata_without_reading_items() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("status.jsonl");
        write_lines(&path, &[message_line(0)]);
        let status = read_transcript_window(
            ReadSource::Jsonl {
                path: &path,
                live_host_present: false,
                messages_view: true,
            },
            TranscriptReadOptions {
                mode: Some(ReadMode::Status),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("status");
        assert_eq!(status.mode, ReadMode::Status);
        assert_eq!(status.source, ThreadReadSource::SessionJsonl);
        assert!(status.source_incomplete);
        assert!(status.items.is_empty());
        assert_eq!(status.total_items, None);
        assert_eq!(status.encoded_bytes, 0);
        assert_eq!(status.skipped_lines, 0);
        assert_eq!(status.max_bytes, THREAD_READ_DEFAULT_BYTES);
        assert!(!status.truncated);
        assert_eq!(status.next_cursor, None);
        let empty = dir.path().join("empty.jsonl");
        std::fs::write(&empty, "").expect("write empty session");
        let empty_status = read_transcript_window(
            ReadSource::Jsonl {
                path: &empty,
                live_host_present: true,
                messages_view: false,
            },
            TranscriptReadOptions {
                mode: Some(ReadMode::Status),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("empty status");
        assert_eq!(empty_status.total_items, Some(0));
        assert!(!empty_status.source_incomplete);
        let live = read_transcript_window(
            ReadSource::Live(&[]),
            TranscriptReadOptions {
                mode: Some(ReadMode::Status),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("live status");
        assert_eq!(live.source, ThreadReadSource::LiveHost);
        assert!(!live.source_incomplete);
        assert_eq!(live.total_items, None);
        let missing = dir.path().join("absent.jsonl");
        let error = read_transcript_window(
            ReadSource::Jsonl {
                path: &missing,
                live_host_present: false,
                messages_view: false,
            },
            TranscriptReadOptions {
                mode: Some(ReadMode::Status),
                ..TranscriptReadOptions::default()
            },
        )
        .expect_err("missing transcript");
        assert_eq!(error.code.as_str(), "not_found");
    }

    #[test]
    fn from_start_reads_the_first_page_forward_instead_of_the_tail() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("from-start.jsonl");
        let lines: Vec<String> = (0..4).map(message_line).collect();
        write_lines(&path, &lines);
        let jsonl = || ReadSource::Jsonl {
            path: &path,
            live_host_present: false,
            messages_view: false,
        };
        let first = read_transcript_window(
            jsonl(),
            TranscriptReadOptions {
                from_start: true,
                max_bytes: Some(1),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("first page");
        assert_eq!(first.mode, ReadMode::Page);
        assert_eq!(first.total_items, Some(4));
        assert_eq!(first.items.len(), 1);
        assert_eq!(first.items[0].get("id").and_then(Value::as_str), Some("e0"));
        assert!(first.truncated);
        let cursor = first.next_cursor.expect("forward cursor");
        assert_eq!(cursor_direction(&cursor), Some(CursorDirection::Forward));
        let second = read_transcript_window(
            jsonl(),
            TranscriptReadOptions {
                max_bytes: Some(1),
                cursor: Some(&cursor),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("second page");
        assert_eq!(second.mode, ReadMode::Page);
        assert_eq!(second.total_items, Some(4));
        assert_eq!(
            second.items[0].get("id").and_then(Value::as_str),
            Some("e1")
        );
    }

    #[test]
    fn tail_defaults_to_sixty_entries_and_enforces_the_tail_argument_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tail-cap.jsonl");
        let lines: Vec<String> = (0..250).map(message_line).collect();
        write_lines(&path, &lines);
        let jsonl = || ReadSource::Jsonl {
            path: &path,
            live_host_present: false,
            messages_view: false,
        };
        let defaulted = read_transcript_window(jsonl(), TranscriptReadOptions::default())
            .expect("default tail");
        assert_eq!(defaulted.items.len(), THREAD_TAIL_DEFAULT_ITEMS);
        assert_eq!(
            defaulted
                .items
                .last()
                .and_then(|item| item.get("id"))
                .and_then(Value::as_str),
            Some("e249")
        );
        assert!(!defaulted.truncated);
        assert_eq!(defaulted.next_cursor, None);
        assert_eq!(defaulted.total_items, None);
        for tail_items in [0usize, THREAD_TAIL_MAX_ITEMS + 1] {
            let failed = read_transcript_window(
                jsonl(),
                TranscriptReadOptions {
                    tail_items: Some(tail_items),
                    ..TranscriptReadOptions::default()
                },
            )
            .expect_err("invalid tail_items");
            assert_eq!(failed.code.as_str(), "invalid_arguments");
            assert!(!failed.next_action.is_empty());
        }
        let at_cap = read_transcript_window(
            jsonl(),
            TranscriptReadOptions {
                tail_items: Some(THREAD_TAIL_MAX_ITEMS),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("at cap");
        assert_eq!(at_cap.items.len(), THREAD_TAIL_MAX_ITEMS);
        assert_eq!(
            at_cap
                .items
                .first()
                .and_then(|item| item.get("id"))
                .and_then(Value::as_str),
            Some("e50")
        );
        assert_eq!(
            at_cap
                .items
                .last()
                .and_then(|item| item.get("id"))
                .and_then(Value::as_str),
            Some("e249")
        );
        let short_path = dir.path().join("short-tail.jsonl");
        write_lines(
            &short_path,
            &[message_line(0), message_line(1), message_line(2)],
        );
        let short_tail = read_transcript_window(
            ReadSource::Jsonl {
                path: &short_path,
                live_host_present: false,
                messages_view: false,
            },
            TranscriptReadOptions {
                tail_items: Some(1),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("short tail");
        assert_eq!(short_tail.items.len(), 1);
        assert_eq!(
            short_tail.items[0].get("id").and_then(Value::as_str),
            Some("e2")
        );
        assert!(!short_tail.truncated);
    }

    #[test]
    fn a_tail_read_rebuilds_lines_longer_than_a_read_chunk_and_multibyte_text() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("long-line.jsonl");
        let header = json!({ "type": "session", "id": "sess-1", "cwd": "/work" });
        let long = json!({
            "type": "message",
            "id": "e-long",
            "message": { "role": "assistant", "content": "한글".repeat(70_000) },
        });
        let lines = vec![
            header.to_string(),
            message_line(0),
            long.to_string(),
            message_line(2),
            "{ torn".to_owned(),
            message_line(3),
        ];
        write_lines(&path, &lines);
        let tail = read_transcript_window(
            ReadSource::Jsonl {
                path: &path,
                live_host_present: false,
                messages_view: false,
            },
            TranscriptReadOptions {
                max_bytes: Some(THREAD_READ_MAX_BYTES as u64),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("tail");
        assert_eq!(tail.items.len(), 5);
        assert_eq!(
            tail.items[0].get("id").and_then(Value::as_str),
            Some("sess-1")
        );
        assert_eq!(
            tail.items[2].get("id").and_then(Value::as_str),
            Some("e-long")
        );
        assert_eq!(
            tail.items
                .last()
                .and_then(|item| item.get("id"))
                .and_then(Value::as_str),
            Some("e3")
        );
        assert_eq!(tail.total_items, Some(5));
        assert_eq!(tail.skipped_lines, 1);
        assert!(!tail.truncated);
    }

    #[test]
    fn status_ignores_a_supplied_tail_cursor() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("status-cursor.jsonl");
        write_lines(&path, &[message_line(0), message_line(1)]);
        let jsonl = || ReadSource::Jsonl {
            path: &path,
            live_host_present: false,
            messages_view: false,
        };
        let first = read_transcript_window(
            jsonl(),
            TranscriptReadOptions {
                max_bytes: Some(1),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("tail");
        let cursor = first.next_cursor.expect("tail cursor");
        let status = read_transcript_window(
            jsonl(),
            TranscriptReadOptions {
                mode: Some(ReadMode::Status),
                cursor: Some(&cursor),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("status");
        assert_eq!(status.mode, ReadMode::Status);
        assert!(status.items.is_empty());
        assert_eq!(status.next_cursor, None);
        assert_eq!(status.total_items, None);
        assert_eq!(status.skipped_lines, 0);
        assert_eq!(status.encoded_bytes, 0);
        assert_eq!(status.max_bytes, THREAD_READ_DEFAULT_BYTES);
    }

    #[test]
    fn a_page_walks_every_entry_once_and_a_forward_cursor_past_the_end_is_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("page.jsonl");
        let page_entries: Vec<Value> = (0..40)
            .map(|index| {
                json!({
                    "type": "message",
                    "id": format!("e{index}"),
                    "message": { "role": "user", "content": "x".repeat(200) },
                })
            })
            .collect();
        let lines: Vec<String> = page_entries.iter().map(Value::to_string).collect();
        write_lines(&path, &lines);
        let jsonl = || ReadSource::Jsonl {
            path: &path,
            live_host_present: false,
            messages_view: false,
        };
        let mut seen: Vec<String> = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0usize;
        loop {
            let page = read_transcript_window(
                jsonl(),
                TranscriptReadOptions {
                    mode: Some(ReadMode::Page),
                    max_bytes: Some(2048),
                    cursor: cursor.as_deref(),
                    ..TranscriptReadOptions::default()
                },
            )
            .expect("page");
            assert!(!page.items.is_empty());
            assert_eq!(page.truncated, page.next_cursor.is_some());
            seen.extend(
                page.items
                    .iter()
                    .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_owned)),
            );
            cursor = page.next_cursor;
            pages += 1;
            assert!(pages < 100);
            if cursor.is_none() {
                break;
            }
        }
        assert!(pages > 1);
        let expected: Vec<String> = (0..40).map(|index| format!("e{index}")).collect();
        assert_eq!(seen, expected);
        let revision = revision_of(&page_entries);
        let past_end = encode_transcript_cursor(&TranscriptCursor::Forward {
            revision,
            offset: 999,
        });
        let empty = read_transcript_window(
            jsonl(),
            TranscriptReadOptions {
                mode: Some(ReadMode::Page),
                cursor: Some(&past_end),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("page past end");
        assert!(empty.items.is_empty());
        assert!(!empty.truncated);
        assert_eq!(empty.next_cursor, None);
        assert_eq!(empty.total_items, Some(40));
    }

    #[test]
    fn the_page_budget_defaults_to_128_kib_caps_at_one_mib_and_advances_on_a_large_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("budget.jsonl");
        write_lines(&path, &[message_line(0)]);
        let jsonl = || ReadSource::Jsonl {
            path: &path,
            live_host_present: false,
            messages_view: false,
        };
        let defaulted = read_transcript_window(
            jsonl(),
            TranscriptReadOptions {
                mode: Some(ReadMode::Page),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("default page");
        assert_eq!(defaulted.max_bytes, THREAD_READ_DEFAULT_BYTES);
        let at_cap = read_transcript_window(
            jsonl(),
            TranscriptReadOptions {
                mode: Some(ReadMode::Page),
                max_bytes: Some(THREAD_READ_MAX_BYTES as u64),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("cap page");
        assert_eq!(at_cap.max_bytes, THREAD_READ_MAX_BYTES);
        let over = read_transcript_window(
            jsonl(),
            TranscriptReadOptions {
                mode: Some(ReadMode::Page),
                max_bytes: Some(THREAD_READ_MAX_BYTES as u64 + 1),
                ..TranscriptReadOptions::default()
            },
        )
        .expect_err("over cap");
        assert_eq!(over.code.as_str(), "message_too_large");
        assert!(!over.next_action.is_empty());
        let zero = read_transcript_window(
            jsonl(),
            TranscriptReadOptions {
                mode: Some(ReadMode::Page),
                max_bytes: Some(0),
                ..TranscriptReadOptions::default()
            },
        )
        .expect_err("zero budget");
        assert_eq!(zero.code.as_str(), "invalid_arguments");
        let huge_path = dir.path().join("huge-item.jsonl");
        let header = json!({ "type": "session", "id": "sess-1" }).to_string();
        let huge = json!({
            "type": "message",
            "id": "huge",
            "message": { "role": "user", "content": "z".repeat(20_000) },
        })
        .to_string();
        write_lines(&huge_path, &[header, huge]);
        let huge_jsonl = || ReadSource::Jsonl {
            path: &huge_path,
            live_host_present: false,
            messages_view: false,
        };
        let first = read_transcript_window(
            huge_jsonl(),
            TranscriptReadOptions {
                mode: Some(ReadMode::Page),
                max_bytes: Some(1024),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("first page");
        assert_eq!(first.items.len(), 1);
        assert!(first.truncated);
        let cursor = first.next_cursor.expect("page cursor");
        let second = read_transcript_window(
            huge_jsonl(),
            TranscriptReadOptions {
                mode: Some(ReadMode::Page),
                max_bytes: Some(1024),
                cursor: Some(&cursor),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("second page");
        assert_eq!(second.items.len(), 1);
        assert_eq!(
            second.items[0].get("id").and_then(Value::as_str),
            Some("huge")
        );
        assert!(!second.truncated);
        assert_eq!(second.next_cursor, None);
    }

    #[test]
    fn the_hard_cap_bounds_a_page_of_a_transcript_larger_than_the_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("over-cap.jsonl");
        let lines: Vec<String> = (0..400)
            .map(|index| {
                json!({
                    "type": "message",
                    "id": format!("e{index}"),
                    "message": { "role": "user", "content": "q".repeat(6000) },
                })
                .to_string()
            })
            .collect();
        write_lines(&path, &lines);
        let page = read_transcript_window(
            ReadSource::Jsonl {
                path: &path,
                live_host_present: false,
                messages_view: false,
            },
            TranscriptReadOptions {
                mode: Some(ReadMode::Page),
                max_bytes: Some(THREAD_READ_MAX_BYTES as u64),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("capped page");
        assert!(page.encoded_bytes <= THREAD_READ_MAX_BYTES);
        assert!(page.truncated);
        assert!(page.next_cursor.is_some());
        assert!(page.items.len() < 400);
    }

    #[test]
    fn empty_and_header_only_session_files_read_as_transcripts_and_missing_guides_recovery() {
        let dir = tempfile::tempdir().expect("tempdir");
        let empty_path = dir.path().join("unflushed.jsonl");
        std::fs::write(&empty_path, "").expect("write empty session");
        let empty = read_transcript_window(
            ReadSource::Jsonl {
                path: &empty_path,
                live_host_present: false,
                messages_view: false,
            },
            TranscriptReadOptions {
                mode: Some(ReadMode::Tail),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("empty tail");
        assert!(empty.items.is_empty());
        assert_eq!(empty.total_items, Some(0));
        assert!(!empty.truncated);
        assert_eq!(empty.next_cursor, None);
        assert_eq!(empty.source, ThreadReadSource::SessionJsonl);
        let header_path = dir.path().join("header-only.jsonl");
        write_lines(
            &header_path,
            &[json!({ "type": "session", "id": "sess-1" }).to_string()],
        );
        let header = read_transcript_window(
            ReadSource::Jsonl {
                path: &header_path,
                live_host_present: false,
                messages_view: false,
            },
            TranscriptReadOptions {
                mode: Some(ReadMode::Tail),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("header tail");
        assert_eq!(header.items.len(), 1);
        assert_eq!(
            header.items[0].get("id").and_then(Value::as_str),
            Some("sess-1")
        );
        let missing_path = dir.path().join("absent.jsonl");
        let missing = read_transcript_window(
            ReadSource::Jsonl {
                path: &missing_path,
                live_host_present: false,
                messages_view: false,
            },
            TranscriptReadOptions {
                mode: Some(ReadMode::Tail),
                ..TranscriptReadOptions::default()
            },
        )
        .expect_err("missing transcript");
        assert_eq!(missing.code.as_str(), "not_found");
        assert!(missing.next_action.contains("thread_list"));
    }

    #[test]
    fn malformed_cursors_are_cursor_invalid_before_the_file_is_opened() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing_path = dir.path().join("never-opened.jsonl");
        let cursors = [
            String::new(),
            "not-a-cursor".to_owned(),
            "!!!!".to_owned(),
            "e30=".to_owned(),
            encode_base64url(b"{}"),
            "0:0:0".to_owned(),
            encode_base64url(b"t1t:123.abc:1:201"),
            encode_base64url(b"t1t:123.abc::2"),
        ];
        for raw in cursors {
            let failed = read_transcript_window(
                ReadSource::Jsonl {
                    path: &missing_path,
                    live_host_present: false,
                    messages_view: false,
                },
                TranscriptReadOptions {
                    mode: Some(ReadMode::Page),
                    cursor: Some(&raw),
                    ..TranscriptReadOptions::default()
                },
            )
            .expect_err("invalid cursor");
            assert_eq!(failed.code.as_str(), "cursor_invalid", "{raw}");
            assert!(!failed.next_action.is_empty());
        }
    }

    #[test]
    fn page_cursors_turn_stale_on_append_truncate_and_rewrite_but_hold_when_unchanged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("stale.jsonl");
        let page_entries: Vec<Value> = (0..20)
            .map(|index| {
                json!({
                    "type": "message",
                    "id": format!("e{index}"),
                    "timestamp": format!("2026-08-23T00:00:{index:02}.000Z"),
                    "message": { "role": "user", "content": "w".repeat(300) },
                })
            })
            .collect();
        let lines: Vec<String> = page_entries.iter().map(Value::to_string).collect();
        write_lines(&path, &lines);
        let first = read_transcript_window(
            ReadSource::Jsonl {
                path: &path,
                live_host_present: false,
                messages_view: false,
            },
            TranscriptReadOptions {
                mode: Some(ReadMode::Page),
                max_bytes: Some(2048),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("first page");
        assert!(first.next_cursor.is_some());
        let cursor = first.next_cursor.expect("cursor");
        let read_cursor = || {
            read_transcript_window(
                ReadSource::Jsonl {
                    path: &path,
                    live_host_present: false,
                    messages_view: false,
                },
                TranscriptReadOptions {
                    mode: Some(ReadMode::Page),
                    max_bytes: Some(2048),
                    cursor: Some(&cursor),
                    ..TranscriptReadOptions::default()
                },
            )
        };
        let a = read_cursor().expect("unchanged page");
        let b = read_cursor().expect("repeated page");
        assert_eq!(a.items, b.items);
        let expect_stale = |lines: &[String]| {
            write_lines(&path, lines);
            let stale = read_cursor().expect_err("stale cursor");
            assert_eq!(stale.code.as_str(), "cursor_stale");
        };
        let mut appended = lines.clone();
        appended.push(
            json!({ "type": "message", "id": "e20", "timestamp": "2026-08-23T00:00:20.000Z" })
                .to_string(),
        );
        expect_stale(&appended);
        expect_stale(&lines[..3]);
        let mut rewritten = lines.clone();
        let mut changed = page_entries[5].clone();
        if let Some(object) = changed.as_object_mut() {
            object.insert("timestamp".to_owned(), json!("2026-08-24T00:00:05.000Z"));
        }
        rewritten[5] = changed.to_string();
        expect_stale(&rewritten);
        write_lines(&path, &lines);
        let restored = read_cursor().expect("restored page");
        assert_eq!(restored.items, a.items);
    }

    #[test]
    fn tail_cursor_pages_keep_the_original_window_and_skipped_line_count() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("skip-window.jsonl");
        write_lines(
            &path,
            &[
                "{bad".to_owned(),
                message_line(0),
                message_line(1),
                message_line(2),
            ],
        );
        let jsonl = || ReadSource::Jsonl {
            path: &path,
            live_host_present: false,
            messages_view: false,
        };
        let first = read_transcript_window(
            jsonl(),
            TranscriptReadOptions {
                tail_items: Some(60),
                max_bytes: Some(1),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("first tail");
        assert_eq!(first.skipped_lines, 1);
        let mut seen: Vec<String> = first
            .items
            .iter()
            .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        let mut cursor = first.next_cursor;
        while let Some(raw) = cursor {
            let page = read_transcript_window(
                jsonl(),
                TranscriptReadOptions {
                    mode: Some(ReadMode::Page),
                    max_bytes: Some(1),
                    cursor: Some(&raw),
                    ..TranscriptReadOptions::default()
                },
            )
            .expect("tail page");
            assert_eq!(page.skipped_lines, 1);
            assert_eq!(page.total_items, Some(3));
            let mut ids: Vec<String> = page
                .items
                .iter()
                .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_owned))
                .collect();
            ids.extend(seen);
            seen = ids;
            assert!(seen.len() <= 3);
            cursor = page.next_cursor;
        }
        assert_eq!(
            seen,
            vec!["e0".to_owned(), "e1".to_owned(), "e2".to_owned()]
        );
    }

    #[test]
    fn tail_cursors_turn_stale_on_shrink_replacement_same_size_rewrite_and_parent_change() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first_cursor = |name: &str, lines: &[String]| {
            let path = dir.path().join(name);
            write_lines(&path, lines);
            let first = read_transcript_window(
                ReadSource::Jsonl {
                    path: &path,
                    live_host_present: false,
                    messages_view: false,
                },
                TranscriptReadOptions {
                    max_bytes: Some(1),
                    ..TranscriptReadOptions::default()
                },
            )
            .expect("first tail");
            (path, first.next_cursor.expect("tail cursor"))
        };
        let entry = |index: usize, parent: &str, content: &str| -> String {
            json!({
                "type": "message",
                "id": format!("e{index}"),
                "parentId": parent,
                "timestamp": format!("2026-08-23T00:00:{index:02}.000Z"),
                "message": { "role": "assistant", "content": content },
            })
            .to_string()
        };
        let lines = vec![entry(0, "none", "item-0"), entry(1, "e0", "item-1")];
        let expect_stale = |path: &Path, cursor: &str| {
            let stale = read_transcript_window(
                ReadSource::Jsonl {
                    path,
                    live_host_present: false,
                    messages_view: false,
                },
                TranscriptReadOptions {
                    mode: Some(ReadMode::Page),
                    cursor: Some(cursor),
                    ..TranscriptReadOptions::default()
                },
            )
            .expect_err("stale tail cursor");
            assert_eq!(stale.code.as_str(), "cursor_stale");
        };
        let (path, cursor) = first_cursor("shrink.jsonl", &lines);
        std::fs::write(&path, "").expect("truncate");
        expect_stale(&path, &cursor);
        // Windows has no std file identity and a rename inside one clock tick keeps the same
        // size and creation time, so replacement detection is only asserted where inodes exist.
        #[cfg(unix)]
        {
            let (path, cursor) = first_cursor("replace.jsonl", &lines);
            let replacement = dir.path().join("replacement.jsonl");
            write_lines(&replacement, &lines);
            std::fs::rename(&replacement, &path).expect("replace");
            expect_stale(&path, &cursor);
        }
        let (path, cursor) = first_cursor("content.jsonl", &lines);
        write_lines(&path, &[lines[0].clone(), entry(1, "e0", "edit-1")]);
        expect_stale(&path, &cursor);
        let (path, cursor) = first_cursor("branch.jsonl", &lines);
        write_lines(&path, &[lines[0].clone(), entry(1, "e9", "item-1")]);
        expect_stale(&path, &cursor);
    }

    #[test]
    fn live_and_jsonl_sources_report_alike_and_return_raw_entries() {
        let mut entries = vec![json!({ "type": "session", "id": "sess-1" })];
        for index in 0..5 {
            entries.push(json!({
                "type": "message",
                "id": format!("e{index}"),
                "message": { "role": "user", "content": format!("item-{index}") },
            }));
        }
        let live = read_transcript_window(
            ReadSource::Live(&entries),
            TranscriptReadOptions {
                tail_items: Some(5),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("live tail");
        assert_eq!(live.source, ThreadReadSource::LiveHost);
        assert!(!live.source_incomplete);
        assert_eq!(live.skipped_lines, 0);
        assert_eq!(live.items, entries[1..].to_vec());
        let empty = read_transcript_window(ReadSource::Live(&[]), TranscriptReadOptions::default())
            .expect("empty live");
        assert!(empty.items.is_empty());
        assert_eq!(empty.source, ThreadReadSource::LiveHost);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("parity.jsonl");
        let lines: Vec<String> = entries.iter().map(Value::to_string).collect();
        write_lines(&path, &lines);
        for (live_host_present, incomplete) in [(true, false), (false, true)] {
            let from_file = read_transcript_window(
                ReadSource::Jsonl {
                    path: &path,
                    live_host_present,
                    messages_view: false,
                },
                TranscriptReadOptions {
                    tail_items: Some(5),
                    ..TranscriptReadOptions::default()
                },
            )
            .expect("file tail");
            assert_eq!(from_file.source, ThreadReadSource::SessionJsonl);
            assert_eq!(from_file.source_incomplete, incomplete);
            assert_eq!(from_file.items, live.items);
        }
        let raw_entry = json!({
            "type": "message",
            "id": "e0",
            "message": { "role": "user", "content": "item-0" },
            "extra": { "nested": [1, 2, 3] },
        });
        let raw_path = dir.path().join("raw.jsonl");
        write_lines(&raw_path, &[raw_entry.to_string()]);
        let raw = read_transcript_window(
            ReadSource::Jsonl {
                path: &raw_path,
                live_host_present: false,
                messages_view: false,
            },
            TranscriptReadOptions {
                tail_items: Some(1),
                ..TranscriptReadOptions::default()
            },
        )
        .expect("raw tail");
        assert_eq!(raw.items, vec![raw_entry.clone()]);
    }

    #[test]
    fn a_tail_of_only_malformed_lines_over_the_scan_ceiling_is_message_too_large() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("malformed-window.jsonl");
        std::fs::write(&path, "bad\n".repeat(THREAD_READ_MAX_BYTES))
            .expect("write malformed session");
        let failed = read_transcript_window(
            ReadSource::Jsonl {
                path: &path,
                live_host_present: false,
                messages_view: false,
            },
            TranscriptReadOptions::default(),
        )
        .expect_err("no message in the window");
        assert_eq!(failed.code.as_str(), "message_too_large");
        assert!(
            failed
                .details
                .as_ref()
                .and_then(|details| details.get("next_cursor"))
                .and_then(Value::as_str)
                .is_some()
        );
    }
}
