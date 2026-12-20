//! One bounded window of a session JSONL file, and the recovery walk over it.
//!
//! Upstream counterpart: `thread/reader-file-window.ts`.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::reader::THREAD_READ_MAX_BYTES;

/// The newline byte that splits JSONL lines; it never occurs inside a UTF-8 sequence.
const NEWLINE: u8 = 0x0a;

/// One JSONL line as an entry. A line that is not a JSON object - malformed syntax, a bare scalar, or a run of
/// non-UTF8 bytes decoded to replacement characters - is `Skipped`; a blank line is `Blank` and not counted.
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedLine {
    Entry(Value),
    Skipped,
    Blank,
}

pub fn parse_line(line: &str) -> ParsedLine {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return ParsedLine::Blank;
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(value) if value.is_object() => ParsedLine::Entry(value),
        _ => ParsedLine::Skipped,
    }
}

/// The file identity a window was chosen from; a recovery walk binds positions to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileSnapshot {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_nanos: i128,
    pub ctime_nanos: i128,
}

#[cfg(unix)]
fn snapshot_of(metadata: &std::fs::Metadata) -> FileSnapshot {
    use std::os::unix::fs::MetadataExt;
    FileSnapshot {
        dev: metadata.dev(),
        ino: metadata.ino(),
        size: metadata.len(),
        mtime_nanos: i128::from(metadata.mtime()) * 1_000_000_000
            + i128::from(metadata.mtime_nsec()),
        ctime_nanos: i128::from(metadata.ctime()) * 1_000_000_000
            + i128::from(metadata.ctime_nsec()),
    }
}

#[cfg(not(unix))]
fn snapshot_of(metadata: &std::fs::Metadata) -> FileSnapshot {
    fn nanos(time: Option<std::time::SystemTime>) -> i128 {
        time.and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |duration| {
                i128::from(duration.as_secs()) * 1_000_000_000 + i128::from(duration.subsec_nanos())
            })
    }
    FileSnapshot {
        dev: 0,
        ino: 0,
        size: metadata.len(),
        mtime_nanos: nanos(metadata.modified().ok()),
        ctime_nanos: nanos(metadata.created().ok()),
    }
}

/// A recovery walk binds positions to this file, including same-size writes between pages.
pub fn file_revision(snapshot: &FileSnapshot) -> String {
    let mut hasher = Sha256::new();
    hasher.update(
        format!(
            "{}:{}:{}:{}",
            snapshot.dev, snapshot.ino, snapshot.mtime_nanos, snapshot.ctime_nanos
        )
        .as_bytes(),
    );
    let digest = hasher.finalize();
    let digest_bytes: &[u8] = digest.as_ref();
    let mut hex = String::with_capacity(64);
    for &byte in digest_bytes {
        hex.push_str(&format!("{byte:02x}"));
    }
    format!("{}.{hex}", snapshot.size)
}

/// The result of one bounded window read: data, a missing file, or a file that moved under the window.
#[derive(Debug, Clone, PartialEq)]
pub enum WindowOutcome<T> {
    Ok(T),
    Missing,
    Changed,
}

/// Where a window starts: the file's last 1 MiB, or an explicit byte offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileWindowOffset {
    Tail,
    Offset(u64),
}

/// Both directions choose at most 1 MiB from metadata before opening the transcript.
pub fn read_file_window<T>(
    path: &Path,
    offset: FileWindowOffset,
    read: impl FnOnce(&mut File, &FileSnapshot, u64, u64) -> std::io::Result<WindowOutcome<T>>,
) -> WindowOutcome<T> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => return WindowOutcome::Missing,
    };
    if !metadata.is_file() {
        return WindowOutcome::Missing;
    }
    let snapshot = snapshot_of(&metadata);
    let max = THREAD_READ_MAX_BYTES as u64;
    let start = match offset {
        FileWindowOffset::Tail => snapshot.size.saturating_sub(max),
        FileWindowOffset::Offset(offset) => offset,
    };
    let end = start.saturating_add(max).min(snapshot.size);
    if start > end {
        return WindowOutcome::Changed;
    }
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return WindowOutcome::Missing,
    };
    let opened = match file.metadata() {
        Ok(metadata) => snapshot_of(&metadata),
        Err(_) => return WindowOutcome::Changed,
    };
    if opened.size != snapshot.size
        || opened.dev != snapshot.dev
        || opened.ino != snapshot.ino
        || opened.ctime_nanos != snapshot.ctime_nanos
    {
        return WindowOutcome::Changed;
    }
    match read(&mut file, &snapshot, start, end) {
        Ok(outcome) => outcome,
        Err(_) => WindowOutcome::Changed,
    }
}

/// Reads exactly `length` bytes starting at `position`; a short file is an error, never a partial chunk.
pub fn read_range(file: &mut File, position: u64, length: usize) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(position))?;
    let mut chunk = vec![0u8; length];
    let mut read = 0usize;
    while read < length {
        let got = file.read(&mut chunk[read..])?;
        if got == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "session file truncated during the read",
            ));
        }
        read += got;
    }
    Ok(chunk)
}

/// One forward recovery page: entries, the bytes they encode to, and where the walk continues.
#[derive(Debug, Clone, PartialEq)]
pub struct RecoveryPage {
    pub items: Vec<Value>,
    pub encoded_bytes: usize,
    pub skipped_lines: usize,
    pub next_offset: Option<u64>,
    pub next_skip: bool,
}

/// Start at a line boundary, or discard the remaining fragments of a line known to exceed the scan ceiling.
pub fn read_recovery_page(
    path: &Path,
    revision: &str,
    offset: u64,
    skip: bool,
    count: usize,
    budget: usize,
) -> WindowOutcome<RecoveryPage> {
    read_file_window(
        path,
        FileWindowOffset::Offset(offset),
        |file, snapshot, start, end| {
            if file_revision(snapshot) != revision {
                return Ok(WindowOutcome::Changed);
            }
            let length = usize::try_from(end - start).unwrap_or(0);
            let chunk = read_range(file, start, length)?;
            let mut items: Vec<Value> = Vec::new();
            let mut encoded_bytes = 0usize;
            let mut skipped_lines = 0usize;
            let mut skip = skip;
            let mut pos = 0usize;
            while pos < chunk.len() && items.len() < count {
                let newline = chunk[pos..]
                    .iter()
                    .position(|&byte| byte == NEWLINE)
                    .map(|index| pos + index);
                if newline.is_none() && end < snapshot.size {
                    // Give a split record a whole window on the next call. Only skip it once it cannot fit even then.
                    if pos == 0 || skip {
                        if !skip {
                            skipped_lines += 1;
                        }
                        skip = true;
                        pos = chunk.len();
                    }
                    break;
                }
                let stop = newline.unwrap_or(chunk.len());
                if !skip {
                    match parse_line(&String::from_utf8_lossy(&chunk[pos..stop])) {
                        ParsedLine::Skipped => skipped_lines += 1,
                        ParsedLine::Blank => {}
                        ParsedLine::Entry(entry) => {
                            let bytes = serde_json::to_string(&entry).map_or(0, |text| text.len());
                            if bytes > budget {
                                skipped_lines += 1;
                            } else if encoded_bytes + bytes > budget {
                                break;
                            } else {
                                items.push(entry);
                                encoded_bytes += bytes;
                            }
                        }
                    }
                }
                skip = false;
                pos = newline.map_or(stop, |newline| newline + 1);
            }
            let next = start + pos as u64;
            let next_offset = (next < snapshot.size).then_some(next);
            Ok(WindowOutcome::Ok(RecoveryPage {
                items,
                encoded_bytes,
                skipped_lines,
                next_offset,
                next_skip: skip,
            }))
        },
    )
}
