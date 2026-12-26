//! Port of the senpi packages/coding-agent/src/core/session-entry-file.ts additions of v2026.10.27-2:
//! fork-source classification (omo#10375), the identity-capturing loader (senpi#4272) and the
//! backed-up torn-final-line repair (senpi#3549, senpi#4295). The base loader stays
//! `session_manager::load_entries_from_file`, which this module shares its parsing with.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::ControlFlow;
use std::path::Path;

use serde_json::Value;

use crate::event_loop_slicer::{EventLoopSlicer, EventLoopSlicerOptions};
use crate::paths::{PathInputOptions, normalize_path};
use crate::session_file_identity::{
    CapturedBase, FileIdentity, LoadedBaseHash, capture_and_close_file_identity,
};
use crate::session_write_recovery::{SessionRecovery, SessionRecoveryCause, backup_torn_bytes};

const SESSION_READ_BUFFER_SIZE: usize = 1024 * 1024;

fn is_header(entry: &Value) -> bool {
    entry.get("type").and_then(Value::as_str) == Some("session")
        && entry.get("id").and_then(Value::as_str).is_some()
}

fn accept_session_entries(entries: Vec<Value>) -> Vec<Value> {
    match entries.first() {
        None => entries,
        Some(header) if is_header(header) => entries,
        Some(_) => Vec::new(),
    }
}

fn read_raw_entries(file: File) -> Vec<Value> {
    read_raw_entries_prepared(file, &mut |_| {}, None)
}

fn read_raw_entries_prepared(
    file: File,
    prepare: &mut dyn FnMut(&mut Value),
    mut base: Option<&mut LoadedBaseHash>,
) -> Vec<Value> {
    let mut reader = BufReader::with_capacity(SESSION_READ_BUFFER_SIZE, file);
    let mut entries = Vec::new();
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buffer);
                if let Some(mut entry) = crate::session_manager::parse_session_entry_line(
                    line.trim_end_matches(['\n', '\r']),
                ) {
                    if let Some(base) = base.as_deref_mut() {
                        base.add(&entry);
                    }
                    prepare(&mut entry);
                    entries.push(entry);
                }
            }
        }
    }
    entries
}

/// Line bytes of one page of `visit_session_entry_pages` when a whole-history read walks a session file.
pub(crate) const SESSION_ENTRY_PAGE_BYTES: usize = 4 * 1024 * 1024;

/// Reads a session file in pages instead of whole (senpi#3968, senpi#7775): each page holds the entries of whole lines
/// totalling at most `page_bytes` bytes (a longer line is a page of its own), handed to `visit` in file order, header
/// included, so a read of a long session never holds every parsed entry at once. `visit` returns `Break` to stop
/// reading. Accepts what `load_entries_from_file` accepts: a file whose first parsed line is not a session header
/// yields no page, and a line that does not parse (a torn final line) is skipped. Returns whether the file is a session;
/// a missing file is none. A read that fails is an error once the entries read before it were visited, so a caller can
/// tell a file it could not read from one that lacks what it looks for.
pub(crate) fn visit_session_entry_pages(
    file_path: &str,
    page_bytes: usize,
    visit: &mut dyn FnMut(Vec<Value>) -> ControlFlow<()>,
) -> std::io::Result<bool> {
    let resolved = normalize_path(file_path, &PathInputOptions::default());
    let file = match File::open(&resolved) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut reader = BufReader::with_capacity(SESSION_READ_BUFFER_SIZE, file);
    let mut page: Vec<Value> = Vec::new();
    let mut page_len = 0usize;
    let mut is_session = false;
    let mut failure = None;
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer) {
            Ok(0) => break,
            Err(error) => {
                failure = Some(error);
                break;
            }
            Ok(_) => {
                let line = String::from_utf8_lossy(&buffer);
                let Some(entry) = crate::session_manager::parse_session_entry_line(
                    line.trim_end_matches(['\n', '\r']),
                ) else {
                    continue;
                };
                if !is_session {
                    if !is_header(&entry) {
                        return Ok(false);
                    }
                    is_session = true;
                }
                if !page.is_empty() && page_len + buffer.len() > page_bytes {
                    page_len = 0;
                    if visit(std::mem::take(&mut page)).is_break() {
                        return Ok(true);
                    }
                }
                page_len += buffer.len();
                page.push(entry);
            }
        }
    }
    if !page.is_empty() {
        let _ = visit(page);
    }
    match failure {
        Some(error) => Err(error),
        None => Ok(is_session),
    }
}

fn read_raw_entries_from_file(file_path: &str) -> Vec<Value> {
    let resolved = normalize_path(file_path, &PathInputOptions::default());
    File::open(&resolved)
        .map(read_raw_entries)
        .unwrap_or_default()
}

/// `loadEntriesFromFile(path, true)`: the accepted entries and the identity of the descriptor they were
/// read from (both from the same descriptor, so a rename in between cannot pair them wrongly).
pub fn load_entries_from_file_with_identity(file_path: &str) -> (Vec<Value>, Option<FileIdentity>) {
    let (entries, identity, _) =
        load_entries_from_file_with_identity_prepared(file_path, &mut |_| {});
    (entries, identity)
}

/// `load_entries_from_file_with_identity` with `prepare` applied to each entry as its line is parsed. The
/// third value is the fingerprint of the counted lines, taken as they are read (senpi#8951).
pub(crate) fn load_entries_from_file_with_identity_prepared(
    file_path: &str,
    prepare: &mut dyn FnMut(&mut Value),
) -> (Vec<Value>, Option<FileIdentity>, Option<CapturedBase>) {
    let resolved = normalize_path(file_path, &PathInputOptions::default());
    let Ok(file) = File::open(&resolved) else {
        return (Vec::new(), None, None);
    };
    let mut base = LoadedBaseHash::default();
    let Ok(identity_handle) = file.try_clone() else {
        let entries = read_raw_entries_prepared(file, prepare, Some(&mut base));
        let loaded = base.finish(entries.len());
        return (accept_session_entries(entries), None, Some(loaded));
    };
    let entries = read_raw_entries_prepared(file, prepare, Some(&mut base));
    let identity = capture_and_close_file_identity(identity_handle, &resolved);
    let loaded = base.finish(entries.len());
    (accept_session_entries(entries), identity, Some(loaded))
}

/// Opens a session file without following a final-component link: a session path swapped for a link after
/// the caller checked it is not followed down to wherever the link leads. On unix the open carries
/// `O_NOFOLLOW`, so a link at the path fails the open instead.
async fn open_no_follow_read(path: &str) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(nix::libc::O_NOFOLLOW);
    options.open(path).await
}

/// `loadEntriesFromFileAsync`: the same accepted entries as `load_entries_from_file`, read with asynchronous
/// I/O so a move or rebind never blocks the runtime on a whole-file read (senpi#3518, no-sync move path),
/// and parsed in slices that yield once `slicer`'s budget is spent (a default slicer when `None`).
pub async fn load_entries_from_file_async(
    file_path: &std::path::Path,
    slicer: Option<EventLoopSlicer>,
) -> Vec<Value> {
    use tokio::io::AsyncBufReadExt;
    let resolved = normalize_path(&file_path.to_string_lossy(), &PathInputOptions::default());
    let Ok(file) = open_no_follow_read(&resolved).await else {
        return Vec::new();
    };
    let mut slicer =
        slicer.unwrap_or_else(|| EventLoopSlicer::new(EventLoopSlicerOptions::default()));
    let mut reader = tokio::io::BufReader::with_capacity(SESSION_READ_BUFFER_SIZE, file);
    let mut entries = Vec::new();
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buffer);
                if let Some(entry) = crate::session_manager::parse_session_entry_line(
                    line.trim_end_matches(['\n', '\r']),
                ) {
                    entries.push(entry);
                }
                if slicer.due() {
                    slicer.yield_now().await;
                }
            }
        }
    }
    accept_session_entries(entries)
}

/// What `fork_from` found in its source: the entries, whether the file had a header, and why it cannot be forked.
#[derive(Clone, Debug, PartialEq)]
pub enum ForkSource {
    Session(Vec<Value>),
    Headerless(Vec<Value>),
    Empty,
    NotASession,
}

fn is_session_shaped_entry(entry: &Value) -> bool {
    entry
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind != "session")
        && entry.get("id").and_then(Value::as_str).is_some()
        && entry
            .get("parentId")
            .is_some_and(|parent| parent.is_null() || parent.is_string())
}

/// Read the source of a fork. A file whose line-1 header was lost but whose every other line is a session
/// entry (`type`, `id`, `parentId`) is still a whole conversation, and a fork writes its own new header
/// anyway, so it is forked rather than refused (omo#10375). Anything else that is not a headed session is
/// reported as what it is: no parsable line at all is empty, parsable lines of another shape are not a session.
pub fn read_fork_source(file_path: &str) -> ForkSource {
    let raw = read_raw_entries_from_file(file_path);
    if raw.is_empty() {
        return ForkSource::Empty;
    }
    if raw.first().is_some_and(is_header) {
        return ForkSource::Session(raw);
    }
    if raw.iter().all(is_session_shaped_entry) {
        return ForkSource::Headerless(raw);
    }
    ForkSource::NotASession
}

/// A torn final line was set aside, or could not be (the copy was refused) and must be set aside before the next append.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FinalLineRepair {
    SetAside(SessionRecovery),
    Deferred,
}

/// Make this process's appends start on a new line. A final line with no newline is either a whole entry
/// written without one (it parses: it is terminated and kept) or a line a crash tore part-way (it does not
/// parse: it was never committed, so it is copied to `<file>.torn-<time>` and the file is cut back to its
/// last complete line, senpi#3549, senpi#4295). Terminating a torn line instead would turn it into a
/// complete, corrupt line that no reader can tell from real corruption. Only the final segment is read,
/// never the whole transcript; anything but a regular file is left to the loader.
pub fn terminate_final_session_line(
    file_path: &Path,
    cause: SessionRecoveryCause,
) -> std::io::Result<Option<FinalLineRepair>> {
    if !std::fs::metadata(file_path).is_ok_and(|metadata| metadata.is_file()) {
        return Ok(None);
    }
    let mut file = OpenOptions::new().read(true).write(true).open(file_path)?;
    let metadata = file.metadata()?;
    let size = metadata.len();
    // Another name for this inode has its own sibling lock, so its writer may still be appending: not even a
    // line is terminated under that uncertainty (senpi#8656).
    // PLATFORM-DIVERGENCE(senpi session-entry-file.ts): the link count is read on Unix only; stable Rust exposes
    // none on Windows.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Ok(Some(FinalLineRepair::Deferred));
        }
    }
    let segment_start = final_segment_start(&mut file, size)?;
    if segment_start == size {
        return Ok(None);
    }
    let mut segment = vec![0u8; (size - segment_start) as usize];
    file.seek(SeekFrom::Start(segment_start))?;
    file.read_exact(&mut segment)?;
    if crate::session_manager::parse_session_entry_line(&String::from_utf8_lossy(&segment))
        .is_some()
    {
        file.seek(SeekFrom::Start(size))?;
        file.write_all(b"\n")?;
        return Ok(None);
    }
    // Deferred, not dropped: a full disk can refuse the copy, so the file is left as it is and the writer
    // sets the tail aside before its first append, which fails with this error if the disk is still full.
    let Ok(recovery) = backup_torn_bytes(file_path, &segment, cause) else {
        return Ok(Some(FinalLineRepair::Deferred));
    };
    // Not synced on purpose: a lost truncate only brings back an uncommitted tail, and the next append syncs.
    file.set_len(segment_start)?;
    Ok(Some(FinalLineRepair::SetAside(recovery)))
}

/// The offset just after the file's last newline (0 when it has none); `size` when it ends in one.
fn final_segment_start(file: &mut File, size: u64) -> std::io::Result<u64> {
    let mut chunk = vec![0u8; (64 * 1024).min(size) as usize];
    let mut end = size;
    while end > 0 {
        let start = end.saturating_sub(chunk.len() as u64);
        let read = (end - start) as usize;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut chunk[..read])?;
        if let Some(newline) = chunk[..read].iter().rposition(|byte| *byte == b'\n') {
            return Ok(start + newline as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, content: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, content).expect("write");
        path
    }

    #[test]
    fn fork_sources_are_classified() {
        let dir = tempfile::tempdir().expect("tempdir");
        let headed = write(
            dir.path(),
            "headed.jsonl",
            "{\"type\":\"session\",\"id\":\"s\"}\n{\"type\":\"message\",\"id\":\"a\",\"parentId\":null}\n",
        );
        assert!(
            matches!(read_fork_source(&headed.to_string_lossy()), ForkSource::Session(entries) if entries.len() == 2)
        );
        let headerless = write(
            dir.path(),
            "headerless.jsonl",
            "{\"type\":\"message\",\"id\":\"a\",\"parentId\":null}\n{\"type\":\"message\",\"id\":\"b\",\"parentId\":\"a\"}\n",
        );
        assert!(
            matches!(read_fork_source(&headerless.to_string_lossy()), ForkSource::Headerless(entries) if entries.len() == 2)
        );
        let empty = write(dir.path(), "empty.jsonl", "\n not json\n");
        assert_eq!(
            read_fork_source(&empty.to_string_lossy()),
            ForkSource::Empty
        );
        assert_eq!(
            read_fork_source(&dir.path().join("missing.jsonl").to_string_lossy()),
            ForkSource::Empty
        );
        let other = write(dir.path(), "other.json", "{\"name\":\"package\"}\n");
        assert_eq!(
            read_fork_source(&other.to_string_lossy()),
            ForkSource::NotASession
        );
        let missing_parent = write(
            dir.path(),
            "partial.jsonl",
            "{\"type\":\"message\",\"id\":\"a\"}\n",
        );
        assert_eq!(
            read_fork_source(&missing_parent.to_string_lossy()),
            ForkSource::NotASession
        );
    }

    #[test]
    fn a_parsable_unterminated_line_is_terminated_and_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write(dir.path(), "s.jsonl", "{\"type\":\"session\",\"id\":\"s\"}");
        assert_eq!(
            terminate_final_session_line(&path, SessionRecoveryCause::Unknown).expect("repair"),
            None
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "{\"type\":\"session\",\"id\":\"s\"}\n"
        );
    }

    // senpi#8656: the other name's writer may still be appending, so not even a line is terminated.
    #[cfg(unix)]
    #[test]
    fn a_multiply_linked_tail_is_deferred_and_left_untouched() {
        let dir = tempfile::tempdir().expect("tempdir");
        for content in [
            "{\"type\":\"session\",\"id\":\"s\"}\n{\"type\":\"mess",
            "{\"type\":\"session\",\"id\":\"s\"}",
        ] {
            let path = write(dir.path(), "s.jsonl", content);
            let alias = dir.path().join("alias.jsonl");
            std::fs::hard_link(&path, &alias).expect("link");
            assert_eq!(
                terminate_final_session_line(&path, SessionRecoveryCause::Unknown).expect("repair"),
                Some(FinalLineRepair::Deferred)
            );
            assert_eq!(std::fs::read_to_string(&path).expect("read"), content);
            std::fs::remove_file(&alias).expect("unlink");
        }
    }

    #[test]
    fn a_torn_line_is_backed_up_and_cut() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write(
            dir.path(),
            "s.jsonl",
            "{\"type\":\"session\",\"id\":\"s\"}\n{\"type\":\"mess",
        );
        let Some(FinalLineRepair::SetAside(recovery)) =
            terminate_final_session_line(&path, SessionRecoveryCause::Unknown).expect("repair")
        else {
            panic!("set aside");
        };
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "{\"type\":\"session\",\"id\":\"s\"}\n"
        );
        assert_eq!(
            std::fs::read_to_string(&recovery.backup_path).expect("backup"),
            "{\"type\":\"mess"
        );
        assert_eq!(recovery.dropped_bytes, 13);
    }

    #[test]
    fn a_terminated_file_and_a_directory_are_left_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write(dir.path(), "s.jsonl", "{\"a\":1}\n");
        assert_eq!(
            terminate_final_session_line(&path, SessionRecoveryCause::Unknown).expect("repair"),
            None
        );
        assert_eq!(
            terminate_final_session_line(dir.path(), SessionRecoveryCause::Unknown)
                .expect("repair"),
            None
        );
    }

    fn long_session(dir: &Path) -> (std::path::PathBuf, Vec<usize>) {
        let mut content = String::from("{\"type\":\"session\",\"id\":\"s\"}\n");
        let mut line_bytes = vec![content.len()];
        for index in 0..40 {
            let line = serde_json::json!({
                "type": "message",
                "id": format!("e{index}"),
                "parentId": null,
                "body": "x".repeat(index * 7 % 50),
            })
            .to_string()
                + "\n";
            line_bytes.push(line.len());
            content.push_str(&line);
        }
        (write(dir, "long.jsonl", &content), line_bytes)
    }

    fn ids(entries: &[Value]) -> Vec<String> {
        entries
            .iter()
            .map(|entry| entry["id"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    #[test]
    fn a_long_session_is_read_in_bounded_pages_without_losing_or_repeating_an_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (path, line_bytes) = long_session(dir.path());
        let path = path.to_string_lossy().into_owned();
        let whole = crate::session_manager::load_entries_from_file(&path);
        let longest = line_bytes.iter().copied().max().unwrap_or_default();
        for page_bytes in [1, 100, longest, longest + 1, 1000, usize::MAX] {
            let mut pages: Vec<Vec<Value>> = Vec::new();
            let is_session = visit_session_entry_pages(&path, page_bytes, &mut |page| {
                pages.push(page);
                ControlFlow::Continue(())
            })
            .expect("readable session");
            assert!(is_session);
            let mut line = 0;
            for page in &pages {
                assert!(!page.is_empty());
                let bytes: usize = line_bytes[line..line + page.len()].iter().sum();
                assert!(
                    page.len() == 1 || bytes <= page_bytes,
                    "a page of {} lines holds {bytes} bytes over {page_bytes}",
                    page.len()
                );
                line += page.len();
            }
            assert_eq!(pages.concat(), whole, "pages of {page_bytes} bytes");
            assert_eq!(ids(&whole).len(), 41);
        }
        let mut single = 0;
        visit_session_entry_pages(&path, longest, &mut |_| {
            single += 1;
            ControlFlow::Continue(())
        })
        .expect("readable session");
        assert!(single > 1, "a long session spans several pages");
    }

    #[test]
    fn a_paged_read_stops_at_the_page_its_visitor_breaks_on() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (path, _) = long_session(dir.path());
        let mut seen: Vec<Value> = Vec::new();
        visit_session_entry_pages(&path.to_string_lossy(), 1, &mut |page| {
            seen.extend(page);
            if seen.len() == 3 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .expect("readable session");
        assert_eq!(ids(&seen), vec!["s", "e0", "e1"]);
    }

    #[test]
    fn a_paged_read_skips_a_torn_final_line_and_refuses_a_headerless_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let torn = write(
            dir.path(),
            "torn.jsonl",
            "{\"type\":\"session\",\"id\":\"s\"}\n{\"type\":\"message\",\"id\":\"a\"}\n{\"type\":\"mess",
        );
        let mut seen: Vec<Value> = Vec::new();
        assert!(
            visit_session_entry_pages(&torn.to_string_lossy(), 1, &mut |page| {
                seen.extend(page);
                ControlFlow::Continue(())
            })
            .expect("readable session")
        );
        assert_eq!(ids(&seen), vec!["s", "a"]);

        let headerless = write(
            dir.path(),
            "headerless.jsonl",
            "{\"type\":\"message\",\"id\":\"a\"}\n{\"type\":\"session\",\"id\":\"s\"}\n",
        );
        let mut pages = 0;
        let mut count = |_: Vec<Value>| -> ControlFlow<()> {
            pages += 1;
            ControlFlow::Continue(())
        };
        assert!(
            !visit_session_entry_pages(&headerless.to_string_lossy(), usize::MAX, &mut count)
                .expect("readable file")
        );
        assert!(
            !visit_session_entry_pages(
                &dir.path().join("missing.jsonl").to_string_lossy(),
                usize::MAX,
                &mut count
            )
            .expect("a missing file is no session")
        );
        // A path that exists but cannot be read is a failure, not a session without entries.
        assert!(
            visit_session_entry_pages(&dir.path().to_string_lossy(), usize::MAX, &mut count)
                .is_err()
        );
        assert_eq!(pages, 0);
    }

    #[tokio::test]
    async fn the_async_loader_matches_the_sync_loader() {
        let dir = tempfile::tempdir().expect("tempdir");
        let headed = write(
            dir.path(),
            "s.jsonl",
            "{\"type\":\"session\",\"id\":\"s\"}\nnot json\n{\"type\":\"message\",\"id\":\"a\"}",
        );
        let loaded = load_entries_from_file_async(&headed, None).await;
        assert_eq!(
            loaded,
            crate::session_manager::load_entries_from_file(&headed.to_string_lossy())
        );
        assert_eq!(loaded.len(), 2);
        let headerless = write(
            dir.path(),
            "h.jsonl",
            "{\"type\":\"message\",\"id\":\"a\"}\n",
        );
        assert!(
            load_entries_from_file_async(&headerless, None)
                .await
                .is_empty()
        );
        assert!(
            load_entries_from_file_async(&dir.path().join("missing"), None)
                .await
                .is_empty()
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_loader_returns_the_identity_of_the_descriptor_it_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write(
            dir.path(),
            "s.jsonl",
            "{\"type\":\"session\",\"id\":\"s\"}\n",
        );
        let (entries, identity) = load_entries_from_file_with_identity(&path.to_string_lossy());
        assert_eq!(entries.len(), 1);
        let identity = identity.expect("identity");
        assert!(crate::session_file_identity::same_file(
            &File::open(&path).expect("open"),
            &identity
        ));
    }
}

/// senpi test/suite/regressions/issue-8951-transcript-load.test.ts (senpi#8951): the loader fingerprints the
/// counted lines during the read, before `prepare` rewrites them.
#[cfg(test)]
mod transcript_load_8951_tests {
    use super::*;
    use crate::session_file_identity::capture_transcript_base;
    use sha2::{Digest, Sha256};

    fn write(dir: &Path, content: &str) -> String {
        let path = dir.join("s.jsonl");
        std::fs::write(&path, content).expect("write");
        path.to_string_lossy().into_owned()
    }

    fn digest(text: &str) -> String {
        let mut hash = Sha256::new();
        hash.update(text.as_bytes());
        hex::encode(hash.finalize())
    }

    #[test]
    fn publishes_the_counted_lines_fingerprint_taken_during_the_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write(
            dir.path(),
            "{\"type\":\"session\",\"id\":\"s\"}\n{\"type\":\"label\",\"id\":\"λ\"}\n{\"type\":\"message\",\"id\":\"e\"}\n",
        );
        let (entries, identity, loaded) =
            load_entries_from_file_with_identity_prepared(&path, &mut |_| {});
        assert!(identity.is_some());
        assert_eq!(entries.len(), 3);
        assert_eq!(
            loaded,
            Some(CapturedBase {
                count: 3,
                id_fingerprint: digest("session\u{0}s\nlabel\u{0}λ\nmessage\u{0}e\n"),
                history: 2,
            })
        );
        assert_eq!(loaded, Some(capture_transcript_base(&entries, None)));
    }

    #[test]
    fn hashes_the_real_id_even_when_prepare_externalizes_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let long_id = "x".repeat(1536);
        let path = write(
            dir.path(),
            &format!(
                "{{\"type\":\"session\",\"id\":\"s\"}}\n{{\"type\":\"message\",\"id\":\"{long_id}\"}}\n"
            ),
        );
        let store = crate::session_resident_store::ResidentStringStore::new(
            crate::session_resident_store::ResidentStringStoreOptions {
                max_bytes: Some(usize::MAX),
                blobs_dir: None,
            },
        );
        let (entries, _, loaded) =
            load_entries_from_file_with_identity_prepared(&path, &mut |entry| {
                store.externalize_in_place_with_min(entry, 1024);
            });
        assert_eq!(
            loaded.map(|loaded| loaded.id_fingerprint),
            Some(digest(&format!("session\u{0}s\nmessage\u{0}{long_id}\n")))
        );
        assert_ne!(entries[1]["id"], Value::String(long_id));
    }

    #[test]
    fn hashes_a_non_string_id_as_undefined_on_both_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write(
            dir.path(),
            "{\"type\":\"session\",\"id\":\"s\"}\n{\"type\":\"label\",\"id\":{\"toString\":0}}\n",
        );
        let (entries, _, loaded) =
            load_entries_from_file_with_identity_prepared(&path, &mut |_| {});
        assert_eq!(
            entries,
            crate::session_manager::load_entries_from_file(&path)
        );
        assert_eq!(
            loaded.map(|loaded| loaded.id_fingerprint),
            Some(digest("session\u{0}s\nlabel\u{0}undefined\n"))
        );
    }
}
