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

// Stable std metadata carries no file identity here; on Windows `snapshot_of_open` adds it from the handle.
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

fn snapshot_of_open(file: &File) -> std::io::Result<FileSnapshot> {
    let snapshot = snapshot_of(&file.metadata()?);
    #[cfg(windows)]
    let snapshot = {
        let (dev, ino) = maho_machine_ops::windows_file_id(file)?;
        FileSnapshot {
            dev,
            ino,
            ..snapshot
        }
    };
    Ok(snapshot)
}

#[cfg(not(windows))]
fn snapshot_at(_path: &Path, metadata: &std::fs::Metadata) -> std::io::Result<FileSnapshot> {
    Ok(snapshot_of(metadata))
}

#[cfg(windows)]
fn snapshot_at(path: &Path, _metadata: &std::fs::Metadata) -> std::io::Result<FileSnapshot> {
    snapshot_of_open(&File::open(path)?)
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
    let snapshot = match snapshot_at(path, &metadata) {
        Ok(snapshot) => snapshot,
        Err(_) => return WindowOutcome::Missing,
    };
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
    let opened = match snapshot_of_open(&file) {
        Ok(opened) => opened,
        Err(_) => return WindowOutcome::Changed,
    };
    if opened.size != snapshot.size
        || opened.dev != snapshot.dev
        || opened.ino != snapshot.ino
        || opened.ctime_nanos != snapshot.ctime_nanos
        || opened.mtime_nanos != snapshot.mtime_nanos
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_line_classifies_objects_blanks_and_non_objects() {
        assert_eq!(parse_line(""), ParsedLine::Blank);
        assert_eq!(parse_line("   \t  "), ParsedLine::Blank);
        assert_eq!(
            parse_line(r#"{"id":"e0","type":"message"}"#),
            ParsedLine::Entry(json!({ "id": "e0", "type": "message" }))
        );
        assert_eq!(parse_line("[1,2,3]"), ParsedLine::Skipped);
        assert_eq!(parse_line("42"), ParsedLine::Skipped);
        assert_eq!(parse_line(r#""scalar""#), ParsedLine::Skipped);
        assert_eq!(parse_line("{not json"), ParsedLine::Skipped);
        assert_eq!(parse_line("\u{fffd}"), ParsedLine::Skipped);
        let lossy = String::from_utf8_lossy(&[0xff, 0xfe]);
        assert_eq!(parse_line(&lossy), ParsedLine::Skipped);
    }

    #[test]
    fn file_revision_changes_on_mtime_or_size_change() {
        let base = FileSnapshot {
            dev: 1,
            ino: 2,
            size: 100,
            mtime_nanos: 1_000_000_000,
            ctime_nanos: 2_000_000_000,
        };
        let revision = file_revision(&base);
        let (size, hex) = revision.split_once('.').expect("revision is <size>.<hash>");
        assert_eq!(size, "100");
        assert_eq!(hex.len(), 64);
        assert!(hex.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_eq!(revision, format!("100.{hex}"));
        assert_eq!(
            file_revision(&base),
            revision,
            "the revision is deterministic"
        );
        let changes = [
            ("size", FileSnapshot { size: 101, ..base }),
            (
                "mtime_nanos",
                FileSnapshot {
                    mtime_nanos: 1_000_000_001,
                    ..base
                },
            ),
            (
                "ctime_nanos",
                FileSnapshot {
                    ctime_nanos: 2_000_000_001,
                    ..base
                },
            ),
            ("dev", FileSnapshot { dev: 9, ..base }),
            ("ino", FileSnapshot { ino: 9, ..base }),
        ];
        for (label, changed) in changes {
            let next = file_revision(&changed);
            assert_ne!(next, revision, "{label} change must change the revision");
            let (next_size, next_hex) = next.split_once('.').expect("revision is <size>.<hash>");
            assert_eq!(next_size, changed.size.to_string().as_str(), "{label}");
            assert_eq!(next_hex.len(), 64, "{label}");
            assert!(next_hex.chars().all(|ch| ch.is_ascii_hexdigit()), "{label}");
        }
    }

    #[test]
    fn read_file_window_handles_missing_offset_bounds_and_tail_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("missing.jsonl");
        let absent: WindowOutcome<(u64, u64)> =
            read_file_window(&missing, FileWindowOffset::Offset(0), |_, _, start, end| {
                Ok(WindowOutcome::Ok((start, end)))
            });
        assert_eq!(absent, WindowOutcome::Missing);
        let directory: WindowOutcome<(u64, u64)> =
            read_file_window(dir.path(), FileWindowOffset::Tail, |_, _, start, end| {
                Ok(WindowOutcome::Ok((start, end)))
            });
        assert_eq!(directory, WindowOutcome::Missing);

        let small = dir.path().join("small.jsonl");
        std::fs::write(&small, b"1234567890").expect("write small file");
        let size = 10u64;
        let beyond: WindowOutcome<(u64, u64)> = read_file_window(
            &small,
            FileWindowOffset::Offset(size + 10),
            |_, _, start, end| Ok(WindowOutcome::Ok((start, end))),
        );
        assert_eq!(beyond, WindowOutcome::Changed);
        let at_end: WindowOutcome<(u64, u64)> = read_file_window(
            &small,
            FileWindowOffset::Offset(size),
            |_, _, start, end| Ok(WindowOutcome::Ok((start, end))),
        );
        assert_eq!(at_end, WindowOutcome::Ok((size, size)));

        let big = dir.path().join("big.jsonl");
        let big_size = THREAD_READ_MAX_BYTES + 4_096;
        std::fs::write(&big, vec![b'a'; big_size]).expect("write large file");
        let tail: WindowOutcome<(u64, u64)> =
            read_file_window(&big, FileWindowOffset::Tail, |_, _, start, end| {
                Ok(WindowOutcome::Ok((start, end)))
            });
        let expected_start = (big_size - THREAD_READ_MAX_BYTES) as u64;
        assert_eq!(
            tail,
            WindowOutcome::Ok((expected_start, big_size as u64)),
            "a tail window starts one capped window back from the end"
        );
    }

    #[test]
    fn read_range_errors_on_truncated_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("short.jsonl");
        std::fs::write(&path, b"abc").expect("write short file");
        let mut file = File::open(&path).expect("open short file");
        let inside = read_range(&mut file, 1, 2).expect("read inside the file");
        assert_eq!(inside, b"bc".to_vec());
        let past_end = read_range(&mut file, 0, 10).expect_err("a short file is an error");
        assert_eq!(past_end.kind(), std::io::ErrorKind::UnexpectedEof);
        let at_eof = read_range(&mut file, 3, 1).expect_err("reading at EOF is an error");
        assert_eq!(at_eof.kind(), std::io::ErrorKind::UnexpectedEof);
        let beyond_eof = read_range(&mut file, 10, 1).expect_err("seeking past EOF is an error");
        assert_eq!(beyond_eof.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn read_recovery_page_handles_revision_mismatch_oversized_skip_and_budget_paging() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("recovery.jsonl");
        let line_a =
            json!({ "id": "a", "message": { "role": "user", "content": "aaa" } }).to_string();
        let line_huge = json!({ "id": "huge", "content": "x".repeat(4_000) }).to_string();
        let line_b =
            json!({ "id": "b", "message": { "role": "user", "content": "bbb" } }).to_string();
        let line_c =
            json!({ "id": "c", "message": { "role": "user", "content": "ccc" } }).to_string();
        assert_eq!(line_a.len(), line_b.len());
        assert_eq!(line_b.len(), line_c.len());
        let content = format!("{line_a}\n{line_huge}\n{line_b}\n{line_c}\n");
        std::fs::write(&path, content.as_bytes()).expect("write recovery file");
        let snapshot =
            snapshot_of_open(&File::open(&path).expect("open recovery file")).expect("snapshot");
        let revision = file_revision(&snapshot);

        let stale = read_recovery_page(&path, "stale-revision", 0, false, 10, 1_024);
        assert!(matches!(stale, WindowOutcome::Changed));

        let skipped = read_recovery_page(&path, &revision, 0, false, 10, 1_024);
        let WindowOutcome::Ok(page) = skipped else {
            panic!("oversized recovery page");
        };
        let ids: Vec<&str> = page
            .items
            .iter()
            .filter_map(|item| item.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(ids, vec!["a", "b", "c"]);
        assert_eq!(page.skipped_lines, 1);
        assert_eq!(
            page.encoded_bytes,
            line_a.len() + line_b.len() + line_c.len()
        );
        assert_eq!(page.next_offset, None);
        assert!(!page.next_skip);

        let budget = line_a.len();
        let mut offset = 0u64;
        let mut seen: Vec<String> = Vec::new();
        let mut pages = 0usize;
        loop {
            pages += 1;
            assert!(pages <= 4, "recovery paging must terminate");
            let outcome = read_recovery_page(&path, &revision, offset, false, 10, budget);
            let WindowOutcome::Ok(page) = outcome else {
                panic!("paged recovery window at offset {offset}");
            };
            assert!(page.encoded_bytes <= budget);
            assert!(!page.next_skip);
            assert_eq!(page.items.len(), 1, "each page carries one entry");
            let expected_skipped = if pages == 1 { 1usize } else { 0 };
            assert_eq!(page.skipped_lines, expected_skipped);
            for item in &page.items {
                seen.push(
                    item.get("id")
                        .and_then(Value::as_str)
                        .expect("entry id")
                        .to_owned(),
                );
            }
            let Some(next) = page.next_offset else {
                break;
            };
            assert!(next > offset, "next_offset advances past the paged entries");
            offset = next;
        }
        assert_eq!(pages, 3);
        assert_eq!(seen, vec!["a".to_owned(), "b".to_owned(), "c".to_owned()]);
    }
}
