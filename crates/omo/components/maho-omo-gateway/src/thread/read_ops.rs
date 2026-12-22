//! `thread_list` and `thread_read` over one host view.
//!
//! Upstream counterpart: `thread/tools/read-ops.ts`. The default scope is the caller's workspace, the same test a send
//! applies; the address book itself spans every workspace the host knows. A session no engine holds is still a thread,
//! listed `inactive` from its session file: one whose endpoint stopped answering (with the endpoint's failure in
//! `error_note`), and one whose session file is in the scanned session directories after its engine closed it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::address_book::{
    AddressEntry, DiskSession, ThreadSurface, find_disk_sessions, read_disk_session,
    session_directory_prefix,
};
use super::addressing::{to_thread_address_entries, workspace_directories, workspace_entries};
use super::backlog::TargetBacklog;
use super::contracts_results::{
    ThreadBacklog, ThreadFileReadReason, ThreadListOk, ThreadReadOk, ThreadReadSource,
    ThreadResultSummary, ThreadStatus, ThreadTranscriptItem, thread_link,
};
use super::contracts_state::ThreadState;
use super::control::locate::{LocatedControl, ThreadCall, book_of, locate_control};
use super::control::operations::{error_json, ok_json};
use super::control::port::{ControlError, ControlResult, SessionControl, control_identity};
use super::errors::{ThreadToolFailure, thread_tool_failure};
use super::host_view::ThreadHostView;
use super::local_entry_page::LocalEntryPageOutcome;
use super::local_read_failure::{
    large_transcript, local_read_failure, local_read_failure_from_transport, transcript_too_large,
};
use super::operation_errors::thread_operation_failure;
use super::paged_reader::{EntryPageOutcome, EntryRead, is_entry_cursor, stale_entry_cursor};
use super::read_item::read_item;
use super::reader::{
    CursorDirection, ReadSource, THREAD_READ_MAX_BYTES, THREAD_TAIL_MAX_ITEMS,
    TranscriptReadOptions, TranscriptSlice, cursor_direction, invalid_read_cursor, is_read_cursor,
    read_transcript_window,
};
use super::retired::{create_retirement_reader, encode_durable_id, retirement_of};
use super::retired_failure::retired_tool_failure;
use super::store_api::GatewayStoreApi;
use super::store_ops::rfc3339;
use super::thread_row::{degraded_row, live_row};
use super::thread_state::listed_states;
use super::types::GatewayEndpointKind;

/// The most session files one list reads, newest first; older inactive threads are left out and counted instead.
pub const LIST_DISK_LIMIT: usize = 200;
/// The most session files one list stats to rank by modification time (`disk-list.ts`).
pub const LIST_DISK_MAX_STATS: usize = 1000;

/// The session files one listing read, and the durable ids of the files in scope it did not read (a session file is
/// named `<creation time>_<id>.jsonl`, so the id is known without reading it).
pub struct ScannedSessions {
    pub sessions: Vec<DiskSession>,
    pub unread: Vec<String>,
}

fn file_durable_id(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    stem.rsplit('_').next().unwrap_or_default().to_owned()
}

/// The session files in the caller's workspace directories (every directory with `all_scope`), newest by modification
/// time first (ranking the newest by name up to `LIST_DISK_MAX_STATS`), and the durable ids of those past `LIST_DISK_LIMIT`.
pub fn scan_listed_sessions(
    sessions_directory: &Path,
    all_scope: bool,
    caller_workspace_root: &str,
) -> ScannedSessions {
    let Ok(dir_entries) = std::fs::read_dir(sessions_directory) else {
        return ScannedSessions {
            sessions: Vec::new(),
            unread: Vec::new(),
        };
    };
    let prefixes: Vec<String> = workspace_directories(caller_workspace_root)
        .iter()
        .map(|root| session_directory_prefix(root.as_str()))
        .collect();
    let mut paths: Vec<PathBuf> = dir_entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_type()
                .is_ok_and(|kind| kind.is_dir() || kind.is_symlink())
        })
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .filter(|name| name.starts_with("--") && name.ends_with("--"))
        .filter(|name| {
            all_scope
                || prefixes
                    .iter()
                    .any(|prefix| name.starts_with(prefix.as_str()))
        })
        .flat_map(|dir| {
            std::fs::read_dir(sessions_directory.join(dir))
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("jsonl"))
        })
        .collect();
    paths.sort_by(|left, right| {
        let left_name = left
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let right_name = right
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        right_name.cmp(left_name).then_with(|| left.cmp(right))
    });
    let mut files: Vec<(PathBuf, std::time::SystemTime)> = paths
        .iter()
        .take(LIST_DISK_MAX_STATS)
        .filter_map(|path| {
            let meta = std::fs::metadata(path).ok()?;
            if !meta.is_file() {
                return None;
            }
            let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            Some((path.clone(), modified))
        })
        .collect();
    files.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    let read_count = files.len().min(LIST_DISK_LIMIT);
    let read_files = &files[..read_count];
    let read_paths: BTreeSet<&Path> = read_files.iter().map(|(path, _)| path.as_path()).collect();
    let sessions: Vec<DiskSession> = read_files
        .iter()
        .filter_map(|(path, _)| read_disk_session(path, None))
        .collect();
    let unread: Vec<String> = paths
        .iter()
        .map(PathBuf::as_path)
        .filter(|path| !read_paths.contains(path))
        .map(file_durable_id)
        .filter(|id| !id.is_empty())
        .collect();
    ScannedSessions { sessions, unread }
}

/// First-match indexes over an address book, so each listed session finds its entry without scanning the whole book.
struct BookLookup<'a> {
    by_id: BTreeMap<&'a str, &'a AddressEntry>,
    by_host_and_id: BTreeMap<&'a str, BTreeMap<&'a str, (usize, &'a AddressEntry)>>,
    by_none_id: BTreeMap<&'a str, (usize, &'a AddressEntry)>,
}

impl<'a> BookLookup<'a> {
    fn new(book: &'a [AddressEntry]) -> Self {
        let mut lookup = Self {
            by_id: BTreeMap::new(),
            by_host_and_id: BTreeMap::new(),
            by_none_id: BTreeMap::new(),
        };
        for (index, entry) in book.iter().enumerate() {
            let thread_id = entry.thread_id.as_str();
            lookup.by_id.entry(thread_id).or_insert(entry);
            match entry.source_host.as_deref() {
                Some(socket) => {
                    lookup
                        .by_host_and_id
                        .entry(socket)
                        .or_default()
                        .entry(thread_id)
                        .or_insert((index, entry));
                }
                None => {
                    lookup.by_none_id.entry(thread_id).or_insert((index, entry));
                }
            }
        }
        lookup
    }

    /// The entry `book.iter().find` would pick for a session on `socket`: the first row with this thread id whose
    /// `source_host` is that socket or absent (a wildcard).
    fn session_entry(&self, thread_id: &str, socket: &str) -> Option<&'a AddressEntry> {
        if let Some(entry) = self.by_id.get(thread_id).copied()
            && entry
                .source_host
                .as_deref()
                .is_none_or(|host| host == socket)
        {
            return Some(entry);
        }
        let host = self
            .by_host_and_id
            .get(socket)
            .and_then(|entries| entries.get(thread_id))
            .copied();
        let wildcard = self.by_none_id.get(thread_id).copied();
        [host, wildcard]
            .into_iter()
            .flatten()
            .min_by_key(|(index, _)| *index)
            .map(|(_, entry)| entry)
    }
}

/// `thread_list`: the live sessions in scope with their listing facts, then the inactive threads the book holds, in
/// the address book's order (newest first), filtered by `states` (every state but `archived` by default).
pub fn list_threads(
    view: &ThreadHostView,
    now: &str,
    caller_workspace_root: &str,
    scanned: &ScannedSessions,
    all_scope: bool,
    states: Option<&[ThreadState]>,
    sessions_directory: Option<&Path>,
) -> ThreadListOk {
    let book = book_of(view, &scanned.sessions, now);
    let lookup = BookLookup::new(&book);
    let scoped: BTreeSet<String> =
        workspace_entries(&to_thread_address_entries(&book), caller_workspace_root)
            .into_iter()
            .map(|entry| entry.thread_id)
            .collect();
    let in_scope = |thread_id: &str| all_scope || scoped.contains(thread_id);
    let retirement = sessions_directory.map(create_retirement_reader);
    let is_retired = |id: &str| {
        retirement
            .as_ref()
            .is_some_and(|read| read(id, None).is_some())
    };
    let order: BTreeMap<&str, usize> = book
        .iter()
        .enumerate()
        .map(|(index, entry)| (entry.thread_id.as_str(), index))
        .collect();
    let scanned_ids: BTreeSet<&str> = scanned
        .sessions
        .iter()
        .map(|session| session.durable_id.as_str())
        .collect();
    let view_disk_ids: BTreeSet<&str> = view
        .disk
        .iter()
        .map(|session| session.durable_id.as_str())
        .collect();
    let mut rows: Vec<(usize, ThreadResultSummary)> = Vec::new();
    let mut listed: BTreeSet<&str> = BTreeSet::new();
    for session in &view.sessions {
        let thread_id = session.thread_id();
        if !in_scope(thread_id) || is_retired(thread_id) {
            continue;
        }
        listed.insert(thread_id);
        let entry = lookup.session_entry(thread_id, &session.socket);
        rows.push((
            order.get(thread_id).copied().unwrap_or(usize::MAX),
            live_row(session, entry, now),
        ));
    }
    for entry in &book {
        let id = entry.thread_id.as_str();
        if entry.status != ThreadStatus::Live
            && (entry.error_note.is_some()
                || scanned_ids.contains(id)
                || view_disk_ids.contains(id))
            && !listed.contains(id)
            && in_scope(id)
            && !is_retired(id)
        {
            rows.push((
                order.get(id).copied().unwrap_or(usize::MAX),
                degraded_row(entry),
            ));
        }
    }
    let shown = listed_states(states);
    rows.retain(|(_, row)| shown.contains(&row.state));
    rows.sort_by_key(|(index, _)| *index);
    let threads: Vec<ThreadResultSummary> = rows.into_iter().map(|(_, row)| row).collect();
    let row_ids: BTreeSet<&str> = threads.iter().map(|row| row.thread.as_str()).collect();
    // An unread file's thread is inactive or archived (only its file knows which), so a filter showing either is
    // partial: how many of those threads this listing dropped.
    let dropped =
        if shown.contains(&ThreadState::Inactive) || shown.contains(&ThreadState::Archived) {
            scanned
                .unread
                .iter()
                .filter(|id| !listed.contains(id.as_str()) && !row_ids.contains(id.as_str()))
                .count()
        } else {
            0
        };
    // An endpoint that did not answer (timed out, an auth or protocol failure) may hold threads this listing reads from
    // their files as inactive; one known dead (its socket gone or refusing) holds none, so only the former makes the
    // listing partial.
    let unanswered = view
        .hosts
        .iter()
        .filter(|host| {
            let failed = host
                .list_sessions
                .as_ref()
                .is_none_or(|listing| listing.error.is_some());
            (failed || host.alive == Some(false)) && host.reason.as_deref() != Some("dead")
        })
        .count();
    let dropped = i64::try_from(dropped).unwrap_or(i64::MAX);
    let unanswered = i64::try_from(unanswered).unwrap_or(i64::MAX);
    ThreadListOk {
        threads,
        scope: if all_scope { "all" } else { "workspace" }.to_owned(),
        inactive_truncated: (dropped > 0).then_some(true),
        inactive_dropped: (dropped > 0).then_some(dropped),
        listing: (unanswered > 0).then(|| "incomplete".to_owned()),
        unanswered_endpoints: (unanswered > 0).then_some(unanswered),
        backlog_error: None,
        devices: None,
        remote_unavailable: None,
        aliases_unavailable: None,
        parentage_error: None,
    }
}

/// Names each listed thread's undelivered messages from this device's gateway store: how many, where, since when. The
/// backlog is an optional detail, so a store that cannot be read (a newer schema, a worker that failed to start) never
/// costs the listing, which is how a stuck gateway is diagnosed: the listing names why the backlog is missing.
pub fn with_backlog(store: &dyn GatewayStoreApi, mut listed: ThreadListOk) -> ThreadListOk {
    if listed.threads.is_empty() {
        return listed;
    }
    let targets: Vec<String> = listed
        .threads
        .iter()
        .map(|thread| thread.thread.clone())
        .collect();
    let backlogs = match store.backlogs(&targets) {
        Ok(backlogs) => backlogs,
        Err(error) => {
            listed.backlog_error = Some(error.message());
            return listed;
        }
    };
    for thread in &mut listed.threads {
        let Some(found) = backlogs.get(&thread.thread) else {
            continue;
        };
        thread.backlog = backlog_of(found);
    }
    listed
}

/// One thread's backlog as a listing row shows it; a thread holding nothing (or nothing with a time) shows none.
fn backlog_of(found: &TargetBacklog) -> Option<ThreadBacklog> {
    Some(ThreadBacklog {
        held: found.held,
        held_by_session: found.held_by_session,
        waiting_in_gateway: found.waiting_in_gateway,
        oldest_at: rfc3339(found.oldest_at?),
    })
}

/// One role vocabulary for both read paths: engine `toolResult` is `tool`; every other non-chat kind is `system`.
pub fn transcript_role(role: Option<&Value>) -> &'static str {
    match role.and_then(Value::as_str) {
        Some("user") => "user",
        Some("assistant") => "assistant",
        Some("toolResult") => "tool",
        _ => "system",
    }
}

fn items_of(messages: &[Value]) -> Vec<ThreadTranscriptItem> {
    messages
        .iter()
        .enumerate()
        .map(|(index, message)| read_item(message, index))
        .collect()
}

/// Options for one `thread_read` call.
#[derive(Default, Clone, Copy)]
pub struct ReadThreadOptions<'a> {
    pub max_bytes: Option<u64>,
    pub cursor: Option<&'a str>,
    pub limit: Option<usize>,
    pub from_start: bool,
    pub on_read_failure: Option<&'a (dyn Fn(&str) + Send + Sync)>,
}

/// `limit` and `from_start` choose the first read's window; a cursor already names one, and they exclude each other.
pub fn conflicting_window(
    limit: Option<usize>,
    from_start: bool,
    cursor: Option<&str>,
) -> Option<ThreadToolFailure> {
    let (field, other) = if from_start && cursor.is_some() {
        ("from_start", "cursor")
    } else if from_start && limit.is_some() {
        ("from_start", "limit")
    } else if limit.is_some() && cursor.is_some() {
        ("limit", "cursor")
    } else {
        return None;
    };
    let next_action = if other == "cursor" {
        format!("Pass {field} on the first read only; follow next_cursor alone after it.")
    } else {
        "Pass from_start to read from the first message, or limit to widen the newest window, not both."
            .to_owned()
    };
    Some(thread_operation_failure(
        "invalid_arguments",
        format!("{field} cannot be combined with {other}. Nothing was read."),
        next_action,
        Some(json!({ "field": field, "conflicts_with": other })),
    ))
}

/// Reads a session's JSONL transcript through the bounded file reader. Entry cursors are always stale on file
/// reads, and when `reason` marks a live-read fallback, whole-file forward/older pages guard against oversized files.
pub fn read_session_file(
    thread_id: &str,
    title: Option<&str>,
    path: &Path,
    options: TranscriptReadOptions<'_>,
    reason: Option<ThreadFileReadReason>,
    error_note: Option<String>,
) -> Value {
    if options.cursor.is_some_and(is_entry_cursor) {
        return error_json(stale_entry_cursor());
    }
    if reason.is_some() {
        let direction = options.cursor.and_then(cursor_direction);
        if options.from_start
            || matches!(
                direction,
                Some(CursorDirection::Forward | CursorDirection::Older)
            )
        {
            match large_transcript(Some(path)) {
                Ok(true) => return error_json(transcript_too_large()),
                Ok(false) => {}
                Err(error) => return error_json(local_read_failure(None, &error.to_string())),
            }
        }
    }
    let slice = match read_transcript_window(
        ReadSource::Jsonl {
            path,
            live_host_present: false,
            messages_view: true,
        },
        options,
    ) {
        Ok(slice) => slice,
        Err(failure) => return error_json(*failure),
    };
    ok_json(&ThreadReadOk {
        thread: thread_id.to_owned(),
        link: thread_link(thread_id, title.unwrap_or_default()),
        items: items_of(&slice.items),
        truncated: slice.truncated,
        next_cursor: slice.next_cursor,
        source: slice.source,
        reason,
        permission_preset: None,
        source_incomplete: Some(slice.source_incomplete),
        error_note,
        device: None,
        queued_turns: None,
        queued_turns_error: None,
        created_by: None,
        metadata: None,
        parentage_error: None,
    })
}

/// A thread with no live owner, read from its session file (a closed thread, or one whose endpoint is dead, which adds
/// the endpoint's failure as `error_note`). Only a thread with no file here is `not_resumable`.
fn read_degraded(
    call: &ThreadCall,
    store: &dyn GatewayStoreApi,
    thread_id: &str,
    options: TranscriptReadOptions<'_>,
) -> Value {
    let entry = call.book.iter().find(|entry| entry.thread_id == thread_id);
    let error_note = entry.and_then(|entry| entry.error_note.clone());
    let title = entry.and_then(|entry| entry.title.as_deref());
    let path = entry
        .and_then(|entry| entry.session_path.clone())
        .or_else(|| {
            let directory = call.sessions_directory.as_ref()?;
            find_disk_sessions(directory, thread_id, true, &[])
                .into_iter()
                .next()
                .map(|session| session.session_path)
        });
    let Some(path) = path else {
        return error_json(thread_tool_failure(
            "not_resumable",
            "The thread has no live owner.",
            "Retry when the target is live.",
            None,
        ));
    };
    let reason = entry
        .filter(|entry| entry.host_unanswered && entry.surface == Some(ThreadSurface::Tui))
        .map(|_| ThreadFileReadReason::HostNotAnswering);
    let read = read_session_file(
        thread_id,
        title,
        Path::new(&path),
        options,
        reason,
        error_note,
    );
    // A not-live thread's queued follow-ups live in this device's store and can still be retracted, so a file
    // read lists them too (#15871).
    crate::thread::queued_turns::with_queued_turns(store, read)
}

fn emit_read_failure_line(
    on_read_failure: Option<&(dyn Fn(&str) + Send + Sync)>,
    thread_id: &str,
    code: &str,
    reason: &str,
) {
    if let Some(callback) = on_read_failure {
        callback(&format!(
            "[thread-read] thread={} code={code} reason={reason}",
            encode_durable_id(thread_id)
        ));
    }
}

fn emit_failure(
    on_read_failure: Option<&(dyn Fn(&str) + Send + Sync)>,
    thread_id: &str,
    failure: &ThreadToolFailure,
) {
    let reason = failure
        .details
        .as_ref()
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or_else(|| failure.code.as_str());
    emit_read_failure_line(on_read_failure, thread_id, failure.code.as_str(), reason);
}

fn emit_json_failure(
    on_read_failure: Option<&(dyn Fn(&str) + Send + Sync)>,
    thread_id: &str,
    answer: &Value,
) {
    if answer.get("kind").and_then(Value::as_str) != Some("error") {
        return;
    }
    let Some(error) = answer.get("error") else {
        return;
    };
    let Some(code) = error.get("code").and_then(Value::as_str) else {
        return;
    };
    let reason = error
        .get("details")
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or(code);
    emit_read_failure_line(on_read_failure, thread_id, code, reason);
}

fn tui_file_fallback(
    store: &dyn GatewayStoreApi,
    control: &dyn SessionControl,
    path: &str,
    window_opts: TranscriptReadOptions<'_>,
    reason: ThreadFileReadReason,
    on_failure: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Value {
    let thread_id = control.thread_id();
    let answer = crate::thread::queued_turns::with_queued_turns(
        store,
        read_session_file(
            thread_id,
            Some(control.title()),
            Path::new(path),
            window_opts,
            Some(reason),
            None,
        ),
    );
    emit_json_failure(on_failure, thread_id, &answer);
    answer
}

async fn paged_read(
    control: &dyn SessionControl,
    options: ReadThreadOptions<'_>,
) -> ControlResult<Option<TranscriptSlice>> {
    if options.from_start {
        return Ok(None);
    }
    let entry_cursor = options.cursor.is_some_and(is_entry_cursor);
    if let Some(raw) = options.cursor
        && !entry_cursor
    {
        if matches!(
            cursor_direction(raw),
            Some(CursorDirection::FileScan | CursorDirection::FileTail)
        ) {
            return Err(ControlError::Refused(Box::new(stale_entry_cursor())));
        }
        return Ok(None);
    }
    let page = control
        .read_entry_page(EntryRead {
            max_bytes: options
                .max_bytes
                .and_then(|bytes| usize::try_from(bytes).ok()),
            cursor: options.cursor.map(str::to_owned),
            window: options.limit.map(|limit| limit.min(THREAD_TAIL_MAX_ITEMS)),
        })
        .await?;
    match page {
        LocalEntryPageOutcome::Unsupported => {
            if entry_cursor {
                Err(ControlError::Refused(Box::new(stale_entry_cursor())))
            } else {
                Ok(None)
            }
        }
        LocalEntryPageOutcome::Page(EntryPageOutcome::Error(error)) => {
            Err(ControlError::Refused(error))
        }
        LocalEntryPageOutcome::Page(EntryPageOutcome::Ok {
            messages,
            truncated,
            next_cursor,
        }) => Ok(Some(TranscriptSlice {
            source: ThreadReadSource::LiveHost,
            source_incomplete: false,
            items: messages,
            truncated,
            next_cursor,
        })),
    }
}

async fn live_transcript_slice(
    control: &dyn SessionControl,
    options: ReadThreadOptions<'_>,
    window_opts: TranscriptReadOptions<'_>,
) -> ControlResult<TranscriptSlice> {
    if let Some(raw) = options.cursor
        && !is_read_cursor(raw)
    {
        return Err(ControlError::Refused(Box::new(invalid_read_cursor())));
    }
    if let Some(slice) = paged_read(control, options).await? {
        return Ok(slice);
    }
    let messages = control.get_messages().await?;
    let slice = read_transcript_window(ReadSource::Live(&messages), window_opts)
        .map_err(ControlError::Refused)?;
    Ok(TranscriptSlice {
        source: slice.source,
        source_incomplete: slice.source_incomplete,
        items: slice.items,
        truncated: slice.truncated,
        next_cursor: slice.next_cursor,
    })
}

/// `thread_read`: the live transcript through the thread's control; else its session file when no engine holds it.
pub async fn read_thread(
    call: &ThreadCall,
    store: &dyn GatewayStoreApi,
    thread: &str,
    all_scope: bool,
    max_bytes: Option<u64>,
    cursor: Option<&str>,
) -> ControlResult<Value> {
    read_thread_with(
        call,
        store,
        thread,
        all_scope,
        ReadThreadOptions {
            max_bytes,
            cursor,
            ..ReadThreadOptions::default()
        },
    )
    .await
}

/// `thread_read` with window options (`limit`, `from_start`) and local read failure telemetry (`on_read_failure`).
pub async fn read_thread_with(
    call: &ThreadCall,
    store: &dyn GatewayStoreApi,
    thread: &str,
    all_scope: bool,
    options: ReadThreadOptions<'_>,
) -> ControlResult<Value> {
    if let Some(failure) = conflicting_window(options.limit, options.from_start, options.cursor) {
        return Ok(error_json(failure));
    }
    if options.limit == Some(0) {
        return Ok(error_json(thread_operation_failure(
            "invalid_arguments",
            "limit must be a positive whole number; received 0.",
            format!(
                "Retry with limit between 1 and {THREAD_TAIL_MAX_ITEMS}, or omit it to take the default."
            ),
            None,
        )));
    }
    if let Some(bytes) = options.max_bytes {
        if bytes == 0 {
            return Ok(error_json(thread_operation_failure(
                "invalid_arguments",
                "max_bytes must be a positive whole number; received 0.",
                format!(
                    "Retry with max_bytes between 1 and {THREAD_READ_MAX_BYTES}, or omit it to take the default."
                ),
                None,
            )));
        }
        if bytes > THREAD_READ_MAX_BYTES as u64 {
            return Ok(error_json(thread_operation_failure(
                "message_too_large",
                format!("max_bytes {bytes} exceeds the {THREAD_READ_MAX_BYTES}-byte hard cap."),
                format!(
                    "Re-read with max_bytes at most {THREAD_READ_MAX_BYTES} and follow next_cursor for the rest of the transcript."
                ),
                None,
            )));
        }
    }
    let window_opts = TranscriptReadOptions {
        mode: None,
        tail_items: options.limit.map(|limit| limit.min(THREAD_TAIL_MAX_ITEMS)),
        max_bytes: options.max_bytes,
        cursor: options.cursor,
        from_start: options.from_start,
    };
    let control = match locate_control(call, thread, all_scope).await {
        LocatedControl::Error(failure) => return Ok(error_json(failure)),
        LocatedControl::NotLive { thread_id, .. } => {
            if let Some(retired) = call
                .sessions_directory
                .as_deref()
                .and_then(|directory| retirement_of(directory, &thread_id, None))
            {
                let failure = retired_tool_failure(&thread_id, &retired, None);
                emit_failure(options.on_read_failure, &thread_id, &failure);
                return Ok(error_json(failure));
            }
            return Ok(read_degraded(call, store, &thread_id, window_opts));
        }
        LocatedControl::Control(control) => control,
    };
    let is_remote = control.device().is_some();
    let id = control.thread_id().to_owned();
    let on_failure = if is_remote {
        None
    } else {
        options.on_read_failure
    };
    if !is_remote
        && let Some(retired) = call
            .sessions_directory
            .as_deref()
            .and_then(|directory| retirement_of(directory, &id, None))
    {
        let failure = retired_tool_failure(&id, &retired, None);
        emit_failure(on_failure, &id, &failure);
        return Ok(error_json(failure));
    }
    if let Some(raw) = options.cursor
        && !is_read_cursor(raw)
    {
        let failure = invalid_read_cursor();
        emit_failure(on_failure, &id, &failure);
        return Ok(error_json(failure));
    }
    let local = if is_remote {
        None
    } else {
        call.view.target_session(&id)
    };
    let tui_path = local
        .filter(|session| session.endpoint_kind == GatewayEndpointKind::Tui)
        .and_then(|session| session.session_path.as_deref());
    if let Some(path) = tui_path
        && local.is_some_and(|session| session.busy_turn)
    {
        return Ok(tui_file_fallback(
            store,
            control.as_ref(),
            path,
            window_opts,
            ThreadFileReadReason::HostBusy,
            on_failure,
        ));
    }
    if let Some(path) = tui_path
        && options
            .cursor
            .and_then(cursor_direction)
            .is_some_and(|direction| {
                matches!(
                    direction,
                    CursorDirection::FileTail | CursorDirection::FileScan
                )
            })
    {
        return Ok(tui_file_fallback(
            store,
            control.as_ref(),
            path,
            window_opts,
            ThreadFileReadReason::FileCursor,
            on_failure,
        ));
    }
    let slice = match live_transcript_slice(control.as_ref(), options, window_opts).await {
        Ok(slice) => slice,
        Err(err) => {
            let err = match err {
                ControlError::Transport(msg)
                    if !is_remote
                        && !msg.starts_with("unsupported:")
                        && !msg.starts_with("device_unavailable:") =>
                {
                    ControlError::Refused(Box::new(local_read_failure_from_transport(&msg)))
                }
                other => other,
            };
            match err {
                ControlError::Refused(failure) => {
                    let fallback_reason = tui_path.and_then(|path| {
                        let reason = match failure
                            .details
                            .as_ref()
                            .and_then(|details| details.get("reason"))
                            .and_then(Value::as_str)
                        {
                            Some("host_busy") => ThreadFileReadReason::HostBusy,
                            Some("request_timeout" | "host_not_answering") => {
                                ThreadFileReadReason::HostNotAnswering
                            }
                            _ => return None,
                        };
                        Some((path, reason))
                    });
                    if let Some((path, reason)) = fallback_reason {
                        return Ok(tui_file_fallback(
                            store,
                            control.as_ref(),
                            path,
                            window_opts,
                            reason,
                            on_failure,
                        ));
                    }
                    emit_failure(on_failure, &id, &failure);
                    return Ok(error_json(*failure));
                }
                ControlError::Transport(msg) => {
                    let code = if msg.starts_with("unsupported:") {
                        "unsupported"
                    } else {
                        "device_unavailable"
                    };
                    emit_read_failure_line(on_failure, &id, code, code);
                    return Err(ControlError::Transport(msg));
                }
            }
        }
    };
    let (thread_id, device) = control_identity(control.as_ref());
    // FAP (#15931): a read reports the preset a live thread on this device runs in, read from the engine's own
    // `get_state`; a read never fails for it — a leg that cannot say, or a state read that fails, leaves it out.
    let permission_preset = control.get_permission_preset().await.unwrap_or_default();
    let result = ok_json(&ThreadReadOk {
        link: thread_link(&thread_id, control.title()),
        thread: thread_id,
        items: items_of(&slice.items),
        truncated: slice.truncated,
        next_cursor: slice.next_cursor,
        source: slice.source,
        reason: None,
        permission_preset,
        source_incomplete: None,
        error_note: None,
        device,
        queued_turns: None,
        queued_turns_error: None,
        created_by: None,
        metadata: None,
        parentage_error: None,
    });
    // A live thread on another device waits in that device's queue, which this device's store must not be
    // consulted for under the same durable id (a local leftover row would be the wrong queue, as in retract).
    if is_remote {
        return Ok(result);
    }
    Ok(crate::thread::queued_turns::with_queued_turns(
        store, result,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::address_book::{AddressBookHost, HostListSessions};
    use crate::thread::host_view::{ThreadHostSession, ThreadHostView};

    fn book_entry(thread_id: &str, source_host: Option<&str>, title: &str) -> AddressEntry {
        AddressEntry {
            durable_id: thread_id.into(),
            routing_id: None,
            name: Some(title.into()),
            cwd: "/repo".into(),
            status: ThreadStatus::Live,
            liveness: ThreadStatus::Live,
            source_host: source_host.map(str::to_owned),
            session_path: None,
            created_at: "2026-12-18T00:00:00.000Z".into(),
            updated_at: Some("2026-12-18T00:00:01.000Z".into()),
            thread_id: thread_id.into(),
            error_note: None,
            host_unanswered: false,
            endpoint: None,
            surface: None,
            alive: true,
            title: Some(title.into()),
            archived: false,
        }
    }

    fn session_in(id: &str, cwd: &str) -> ThreadHostSession {
        ThreadHostSession::from_listing(
            &serde_json::json!({
                "sessionId": id,
                "durableSessionId": id,
                "cwd": cwd,
                "status": "open",
                "activity": "idle",
            }),
            "/run/i-1.sock",
            GatewayEndpointKind::RpcHost,
            &[],
        )
        .expect("session")
    }

    fn session(id: &str) -> ThreadHostSession {
        session_in(id, "/work/builder")
    }

    fn scoped_session(id: &str) -> ThreadHostSession {
        session_in(id, ROOT)
    }

    fn host(
        listing: Option<HostListSessions>,
        alive: Option<bool>,
        reason: &str,
    ) -> AddressBookHost {
        AddressBookHost {
            socket: "/run/i-1.sock".into(),
            list_sessions: listing,
            endpoint_kind: Some(GatewayEndpointKind::RpcHost),
            alive,
            reason: Some(reason.to_owned()),
            legacy: false,
        }
    }

    fn none() -> ScannedSessions {
        ScannedSessions {
            sessions: Vec::new(),
            unread: Vec::new(),
        }
    }

    const NOW: &str = "2026-11-02T00:00:00.000Z";
    const ROOT: &str = "/work";

    #[test]
    fn an_unanswered_endpoint_makes_the_listing_incomplete_but_a_dead_one_does_not() {
        let view = ThreadHostView {
            sessions: vec![session("d-1")],
            hosts: vec![host(
                Some(HostListSessions::failed("timeout")),
                None,
                "timeout",
            )],
            disk: Vec::new(),
        };
        let ok = list_threads(&view, NOW, ROOT, &none(), false, None, None);
        assert_eq!(ok.listing.as_deref(), Some("incomplete"));
        assert_eq!(ok.unanswered_endpoints, Some(1));

        let dead = ThreadHostView {
            sessions: vec![session("d-1")],
            hosts: vec![host(None, Some(false), "dead")],
            disk: Vec::new(),
        };
        let ok = list_threads(&dead, NOW, ROOT, &none(), false, None, None);
        assert_eq!(ok.listing, None);
        assert_eq!(ok.unanswered_endpoints, None);
    }

    #[test]
    fn unread_session_files_are_counted_only_when_the_filter_shows_inactive_or_archived() {
        let view = ThreadHostView {
            sessions: vec![session("d-1")],
            hosts: vec![host(Some(HostListSessions::ok(Vec::new())), Some(true), "")],
            disk: Vec::new(),
        };
        let scanned = ScannedSessions {
            sessions: Vec::new(),
            unread: vec!["d-2".into(), "d-3".into()],
        };
        let dropped = list_threads(
            &view,
            NOW,
            ROOT,
            &scanned,
            false,
            Some(&[ThreadState::Inactive]),
            None,
        );
        assert_eq!(dropped.inactive_dropped, Some(2));
        assert_eq!(dropped.inactive_truncated, Some(true));
        let listable = list_threads(
            &view,
            NOW,
            ROOT,
            &scanned,
            false,
            Some(&[ThreadState::Idle]),
            None,
        );
        assert_eq!(listable.inactive_dropped, None);
        assert_eq!(listable.inactive_truncated, None);
    }

    #[test]
    fn a_deleted_cwd_under_a_git_root_lists_cleanly_for_many_sessions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join(".git")).expect("git dir");
        let removed = root.join("deleted-worktree").to_string_lossy().into_owned();
        let sessions: Vec<ThreadHostSession> = (0..50)
            .map(|index| {
                ThreadHostSession::from_listing(
                    &serde_json::json!({
                        "sessionId": format!("s-{index}"),
                        "durableSessionId": format!("t-{index}"),
                        "cwd": removed,
                        "status": "open",
                        "activity": "idle",
                    }),
                    "/run/live.sock",
                    GatewayEndpointKind::RpcHost,
                    &[],
                )
                .expect("session")
            })
            .collect();
        let view = ThreadHostView {
            hosts: vec![AddressBookHost {
                socket: "/run/live.sock".into(),
                list_sessions: Some(HostListSessions::ok(
                    sessions
                        .iter()
                        .map(ThreadHostSession::host_session)
                        .collect(),
                )),
                endpoint_kind: Some(GatewayEndpointKind::RpcHost),
                alive: Some(true),
                reason: None,
                legacy: false,
            }],
            sessions,
            disk: Vec::new(),
        };
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("elsewhere");
        let elsewhere = elsewhere.to_string_lossy().into_owned();
        let unrelated = list_threads(&view, NOW, &elsewhere, &none(), false, None, None);
        assert!(unrelated.threads.is_empty());
        assert_eq!(unrelated.scope, "workspace");

        let root_text = root.to_string_lossy().into_owned();
        let listed = list_threads(&view, NOW, &root_text, &none(), false, None, None);
        assert_eq!(listed.threads.len(), 50);
    }

    #[test]
    fn session_lookup_keeps_exact_host_and_first_match_order() {
        let book = [
            book_entry("t-1", Some("/sock-a"), "from-host-a"),
            book_entry("t-1", Some("/sock-b"), "from-host-b"),
            book_entry("t-1", None, "wildcard"),
            book_entry("t-1", Some("/sock-a"), "from-host-a-again"),
            book_entry("t-2", None, "only-wildcard"),
            book_entry("t-3", None, "early-wildcard"),
            book_entry("t-3", Some("/sock-a"), "late-host-a"),
        ];
        let lookup = BookLookup::new(&book);
        let expected = |thread_id: &str, socket: &str| {
            book.iter().find(|entry| {
                entry.thread_id == thread_id
                    && entry
                        .source_host
                        .as_deref()
                        .is_none_or(|host| host == socket)
            })
        };
        let cases: [(&str, &str, Option<&str>); 6] = [
            ("t-1", "/sock-a", Some("from-host-a")),
            ("t-1", "/sock-b", Some("from-host-b")),
            ("t-1", "/sock-c", Some("wildcard")),
            ("t-2", "/sock-a", Some("only-wildcard")),
            ("t-3", "/sock-a", Some("early-wildcard")),
            ("t-missing", "/sock-a", None),
        ];
        for (thread_id, socket, title) in cases {
            let found = lookup.session_entry(thread_id, socket);
            assert_eq!(found.and_then(|entry| entry.name.as_deref()), title);
            assert_eq!(found, expected(thread_id, socket));
        }
    }

    #[test]
    fn a_backlog_with_no_oldest_time_is_not_shown() {
        assert_eq!(backlog_of(&TargetBacklog::default()), None);
        let shown = backlog_of(&TargetBacklog {
            held: 3,
            held_bytes: 30,
            held_by_session: 1,
            waiting_in_gateway: 2,
            oldest_at: Some(0),
            frees_at: None,
        })
        .expect("backlog");
        assert_eq!(shown.held, 3);
        assert_eq!(shown.waiting_in_gateway, 2);
        assert_eq!(shown.oldest_at, "1970-01-01T00:00:00.000Z");
    }

    #[test]
    fn with_backlog_attaches_backlogs_and_records_store_error_without_failing_listing() {
        use std::sync::Arc;

        use crate::gateway_database_path;
        use crate::thread::schema::GATEWAY_MIGRATIONS;
        use crate::thread::store::{GatewayStoreOptions, create_gateway_store};
        use crate::thread::types::{
            EnqueueOutcome, EnqueueRequest, EnvelopeOrigin, GatewayDeliveryMode, Provenance,
            ReceiptRef,
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let mut store_opts = GatewayStoreOptions::new(dir.path().to_string_lossy().into_owned());
        store_opts.now = Some(Arc::new(|| 1_000));
        let store = create_gateway_store(store_opts).expect("store");
        let sent = store
            .enqueue(&EnqueueRequest {
                provenance: Provenance {
                    workspace: "w".into(),
                    project: "p".into(),
                    lane: None,
                    session: None,
                },
                now: 1_000,
                delivery_id: "d-msg-1".into(),
                target_durable_id: "d-1".into(),
                sender_principal: "session:sender".into(),
                rate_principal: None,
                sender_node: "sender".into(),
                sender_turn: None,
                cause_delivery_id: None,
                claimed_root_id: None,
                origin: EnvelopeOrigin::Session {
                    session: "sender".into(),
                },
                actor: "sender".into(),
                body: "hello".into(),
                mode: GatewayDeliveryMode::FollowUp,
                expected_turn_id: None,
                receipt: ReceiptRef {
                    idempotency_key: "d-msg-1".into(),
                    args_hash: "d-msg-1".into(),
                },
                endpoint_kind: None,
                collapse_key: None,
                notice: None,
            })
            .expect("enqueue");
        assert!(matches!(sent, EnqueueOutcome::Inserted { .. }));

        let sessions = vec![session("d-1"), session("d-quiet")];
        let view = ThreadHostView {
            hosts: vec![host(
                Some(HostListSessions::ok(
                    sessions
                        .iter()
                        .map(ThreadHostSession::host_session)
                        .collect(),
                )),
                Some(true),
                "",
            )],
            sessions,
            disk: Vec::new(),
        };
        let listed = list_threads(&view, NOW, "/work/builder", &none(), false, None, None);
        let with = with_backlog(store.as_ref(), listed);
        assert_eq!(with.backlog_error, None);
        let row1 = with
            .threads
            .iter()
            .find(|t| t.thread == "d-1")
            .expect("d-1 row");
        assert_eq!(
            row1.backlog,
            Some(ThreadBacklog {
                held: 1,
                held_by_session: 0,
                waiting_in_gateway: 1,
                oldest_at: "1970-01-01T00:00:01.000Z".into(),
            })
        );
        let quiet = with
            .threads
            .iter()
            .find(|t| t.thread == "d-quiet")
            .expect("d-quiet row");
        assert_eq!(quiet.backlog, None);

        // A store another binary migrated past this one sets backlog_error and preserves the listing.
        let other = rusqlite::Connection::open(gateway_database_path(dir.path()))
            .expect("newer binary connection");
        other
            .execute_batch(&format!(
                "DELETE FROM gateway_meta WHERE key = 'reader_floor'; PRAGMA user_version = {}",
                GATEWAY_MIGRATIONS.len() + 1
            ))
            .expect("bump schema");
        let empty = with_backlog(
            store.as_ref(),
            ThreadListOk {
                threads: Vec::new(),
                scope: "workspace".into(),
                inactive_truncated: None,
                inactive_dropped: None,
                listing: None,
                unanswered_endpoints: None,
                backlog_error: None,
                devices: None,
                remote_unavailable: None,
                aliases_unavailable: None,
                parentage_error: None,
            },
        );
        assert_eq!(empty.backlog_error, None);

        let broken = with_backlog(
            store.as_ref(),
            list_threads(&view, NOW, "/work/builder", &none(), false, None, None),
        );
        assert_eq!(broken.threads.len(), 2);
        assert!(
            broken
                .backlog_error
                .as_deref()
                .is_some_and(|message| message.contains("newer"))
        );
    }

    #[test]
    fn scan_listed_sessions_ranks_by_mtime_and_counts_unread_for_inactive_and_archived() {
        use std::io::Write;

        let dir = tempfile::tempdir().expect("tempdir");
        let sessions_dir = dir.path().join("sessions");
        let project = sessions_dir.join("--work--");
        std::fs::create_dir_all(&project).expect("create dir");
        let mut ids = Vec::new();
        for index in 0..203usize {
            let id = format!("0195f0c2-1a2b-7c3d-8e4f-{index:012x}");
            let created = format!("2026-01-01T00-{:02}-{:02}-000Z", index / 60, index % 60);
            let file_path = project.join(format!("{created}_{id}.jsonl"));
            let mut file = std::fs::File::create(&file_path).expect("create");
            let header = serde_json::json!({
                "type": "session",
                "version": 3,
                "id": id,
                "cwd": "/work",
                "timestamp": "2026-01-01T00:00:00.000Z",
            });
            writeln!(file, "{header}").expect("write");
            if index == 202 {
                let archived = serde_json::json!({
                    "type": "custom",
                    "customType": "session_archived",
                    "data": { "archived": true },
                    "timestamp": "2026-01-01T00:05:00.000Z",
                });
                writeln!(file, "{archived}").expect("write archived");
            }
            let modified = std::time::UNIX_EPOCH
                + std::time::Duration::from_secs(1_800_000_000 + index as u64);
            file.set_modified(modified).expect("set_modified");
            ids.push(id);
        }

        let scanned = scan_listed_sessions(&sessions_dir, true, ROOT);
        assert_eq!(scanned.sessions.len(), 200);
        assert_eq!(scanned.unread.len(), 3);
        assert!(scanned.unread.contains(&ids[0]));
        assert!(scanned.unread.contains(&ids[1]));
        assert!(scanned.unread.contains(&ids[2]));

        // The oldest unread file (ids[0]) is running live, so only 2 unread files are inactive/archived.
        let view = ThreadHostView {
            sessions: vec![session(&ids[0])],
            hosts: Vec::new(),
            disk: Vec::new(),
        };
        let default_listed = list_threads(&view, NOW, ROOT, &scanned, true, None, None);
        assert_eq!(default_listed.inactive_truncated, Some(true));
        assert_eq!(default_listed.inactive_dropped, Some(2));
        assert!(
            default_listed
                .threads
                .iter()
                .any(|row| row.thread == ids[0])
        );
        assert!(
            !default_listed
                .threads
                .iter()
                .any(|row| row.thread == ids[202])
        );

        let archived_listed = list_threads(
            &view,
            NOW,
            ROOT,
            &scanned,
            true,
            Some(&[ThreadState::Archived]),
            None,
        );
        assert_eq!(archived_listed.inactive_truncated, Some(true));
        assert_eq!(archived_listed.inactive_dropped, Some(2));
        assert_eq!(archived_listed.threads.len(), 1);
        assert_eq!(archived_listed.threads[0].thread, ids[202]);
        assert_eq!(archived_listed.threads[0].state, ThreadState::Archived);

        let live_only = list_threads(
            &view,
            NOW,
            ROOT,
            &scanned,
            true,
            Some(&[ThreadState::Running, ThreadState::Idle]),
            None,
        );
        assert_eq!(live_only.inactive_dropped, None);
        assert_eq!(live_only.inactive_truncated, None);
    }

    #[test]
    fn list_threads_keeps_live_unresponsive_note_when_workspace_scan_also_sees_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sessions_dir = dir.path().join("sessions");
        let project = sessions_dir.join("--work--");
        std::fs::create_dir_all(&project).expect("mkdir");
        let file = project.join("2026-11-01T00-00-00-000Z_d-unresp.jsonl");
        let header = serde_json::json!({
            "type": "session",
            "version": 3,
            "id": "d-unresp",
            "cwd": "/work",
            "timestamp": "2026-11-01T00:00:00.000Z",
        });
        std::fs::write(&file, format!("{header}\n")).expect("write");

        let socket = "/run/t-slow.sock";
        let claimed = read_disk_session(&file, Some(socket)).expect("claimed");
        let scanned = scan_listed_sessions(&sessions_dir, true, ROOT);
        let view = ThreadHostView {
            sessions: Vec::new(),
            hosts: vec![AddressBookHost {
                socket: socket.to_owned(),
                list_sessions: None,
                endpoint_kind: Some(GatewayEndpointKind::Tui),
                alive: Some(false),
                reason: Some("live_unresponsive".into()),
                legacy: false,
            }],
            disk: vec![claimed],
        };
        let listed = list_threads(&view, NOW, ROOT, &scanned, true, None, None);
        assert_eq!(listed.listing.as_deref(), Some("incomplete"));
        assert_eq!(listed.unanswered_endpoints, Some(1));
        assert_eq!(listed.threads.len(), 1);
        assert_eq!(listed.threads[0].thread, "d-unresp");
        assert_eq!(
            listed.threads[0].error_note.as_deref(),
            Some("live_unresponsive")
        );
    }

    struct ScriptedPort {
        replies: std::sync::Mutex<std::collections::VecDeque<Result<Value, String>>>,
        sent: std::sync::Mutex<Vec<Value>>,
    }

    impl ScriptedPort {
        fn new(replies: Vec<Result<Value, String>>) -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self {
                replies: std::sync::Mutex::new(replies.into()),
                sent: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn sent_types(&self) -> Vec<String> {
            self.sent
                .lock()
                .expect("sent")
                .iter()
                .filter_map(|command| {
                    command
                        .get("type")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect()
        }
    }

    impl crate::thread::host_view::SessionCommandPort for ScriptedPort {
        fn send(&self, command: Value) -> crate::thread::adapter::BoxFuture<Result<Value, String>> {
            self.sent.lock().expect("sent").push(command);
            let reply = self
                .replies
                .lock()
                .expect("replies")
                .pop_front()
                .unwrap_or_else(|| Err("unexpected command".to_owned()));
            Box::pin(async move { reply })
        }
    }

    struct ScriptedHost {
        view: ThreadHostView,
        port: std::sync::Arc<ScriptedPort>,
    }

    impl crate::thread::host_view::ThreadHost for ScriptedHost {
        fn list_view(&self) -> crate::thread::adapter::BoxFuture<Result<ThreadHostView, String>> {
            let view = self.view.clone();
            Box::pin(async move { Ok(view) })
        }

        fn session_port(
            &self,
            _session: &ThreadHostSession,
        ) -> std::sync::Arc<dyn crate::thread::host_view::SessionCommandPort> {
            self.port.clone()
        }
    }

    fn write_jsonl_messages(path: &Path, id: &str, messages: &[(&str, &str)]) {
        let mut lines = vec![
            json!({
                "type": "session",
                "version": 3,
                "id": id,
                "cwd": "/work",
                "timestamp": "2026-11-01T00:00:00.000Z",
            })
            .to_string(),
        ];
        for (index, (role, content)) in messages.iter().enumerate() {
            lines.push(
                json!({
                    "type": "message",
                    "id": format!("m{index}"),
                    "message": { "role": role, "content": content },
                })
                .to_string(),
            );
        }
        std::fs::write(path, format!("{}\n", lines.join("\n"))).expect("write jsonl");
    }

    fn test_call(
        view: ThreadHostView,
        book: Vec<AddressEntry>,
        port: std::sync::Arc<ScriptedPort>,
        sessions_directory: Option<PathBuf>,
    ) -> ThreadCall {
        let host = std::sync::Arc::new(ScriptedHost {
            view: view.clone(),
            port,
        });
        ThreadCall {
            host,
            view,
            book,
            caller_id: "caller".to_owned(),
            caller_workspace_root: ROOT.to_owned(),
            sessions_directory,
            remote: None,
            now: NOW.to_owned(),
        }
    }

    fn live_view(sessions: Vec<ThreadHostSession>) -> ThreadHostView {
        let host_sessions = sessions
            .iter()
            .map(ThreadHostSession::host_session)
            .collect();
        let socket = sessions
            .first()
            .map(|session| session.socket.clone())
            .unwrap_or_else(|| "/run/i-1.sock".to_owned());
        let endpoint_kind = sessions
            .first()
            .map(|session| session.endpoint_kind)
            .unwrap_or(GatewayEndpointKind::RpcHost);
        ThreadHostView {
            hosts: vec![AddressBookHost {
                socket,
                list_sessions: Some(HostListSessions::ok(host_sessions)),
                endpoint_kind: Some(endpoint_kind),
                alive: Some(true),
                reason: None,
                legacy: false,
            }],
            sessions,
            disk: Vec::new(),
        }
    }

    #[test]
    fn list_threads_excludes_retired_live_and_inactive_threads_until_reopened() {
        use crate::thread::retired::{record_reopen, retire_thread};
        use crate::thread::retired_failure::Retirement;

        let dir = tempfile::tempdir().expect("tempdir");
        let sessions_dir = dir.path().join("sessions");
        let project = sessions_dir.join("--work--");
        std::fs::create_dir_all(&project).expect("mkdir");
        let inactive_file = project.join("2026-11-01T00-00-00-000Z_d-inactive.jsonl");
        write_jsonl_messages(&inactive_file, "d-inactive", &[("user", "hi")]);

        let view = live_view(vec![session("d-live"), session("d-keep")]);
        let scanned = scan_listed_sessions(&sessions_dir, true, ROOT);
        let retirement = Retirement {
            retired_at: 1_000,
            role: None,
            successor: None,
        };
        retire_thread(&sessions_dir, "d-live", &retirement).expect("retire live");
        retire_thread(&sessions_dir, "d-inactive", &retirement).expect("retire inactive");

        let hidden = list_threads(&view, NOW, ROOT, &scanned, true, None, Some(&sessions_dir));
        let hidden_ids: Vec<&str> = hidden
            .threads
            .iter()
            .map(|row| row.thread.as_str())
            .collect();
        assert_eq!(hidden_ids, vec!["d-keep"]);

        record_reopen(&sessions_dir, "d-live", 2_000).expect("reopen live");
        record_reopen(&sessions_dir, "d-inactive", 2_000).expect("reopen inactive");

        let reopened = list_threads(&view, NOW, ROOT, &scanned, true, None, Some(&sessions_dir));
        let reopened_ids: BTreeSet<&str> = reopened
            .threads
            .iter()
            .map(|row| row.thread.as_str())
            .collect();
        assert!(reopened_ids.contains("d-keep"));
        assert!(reopened_ids.contains("d-live"));
        assert!(reopened_ids.contains("d-inactive"));
    }

    #[test]
    fn read_degraded_sets_host_not_answering_reason_only_for_unanswered_tui_entries() {
        use crate::thread::store::{GatewayStoreOptions, create_gateway_store};

        let dir = tempfile::tempdir().expect("tempdir");
        let store = create_gateway_store(GatewayStoreOptions::new(
            dir.path().to_string_lossy().into_owned(),
        ))
        .expect("store");
        let file = dir.path().join("degraded.jsonl");
        write_jsonl_messages(&file, "d-tui", &[("user", "from file")]);
        let path_str = file.to_string_lossy().into_owned();

        let make_entry = |id: &str, host_unanswered: bool, surface: Option<ThreadSurface>| {
            let mut entry = book_entry(id, None, "TUI");
            entry.status = ThreadStatus::Resumable;
            entry.liveness = ThreadStatus::Resumable;
            entry.session_path = Some(path_str.clone());
            entry.host_unanswered = host_unanswered;
            entry.surface = surface;
            entry.error_note = host_unanswered.then(|| "live_unresponsive".to_owned());
            entry
        };
        let book = vec![
            make_entry("d-tui", true, Some(ThreadSurface::Tui)),
            make_entry("d-daemon", true, Some(ThreadSurface::Daemon)),
            make_entry("d-closed-tui", false, Some(ThreadSurface::Tui)),
        ];
        let call = test_call(
            ThreadHostView::default(),
            book,
            ScriptedPort::new(Vec::new()),
            None,
        );

        let unanswered_tui = read_degraded(
            &call,
            store.as_ref(),
            "d-tui",
            TranscriptReadOptions::default(),
        );
        assert_eq!(unanswered_tui["kind"], "ok", "{unanswered_tui}");
        assert_eq!(unanswered_tui["source"], "session_jsonl");
        assert_eq!(unanswered_tui["reason"], "host_not_answering");
        assert_eq!(unanswered_tui["error_note"], "live_unresponsive");
        assert_eq!(unanswered_tui["items"][0]["content"], "\"from file\"");

        let unanswered_daemon = read_degraded(
            &call,
            store.as_ref(),
            "d-daemon",
            TranscriptReadOptions::default(),
        );
        assert_eq!(unanswered_daemon["kind"], "ok", "{unanswered_daemon}");
        assert!(unanswered_daemon.get("reason").is_none());

        let closed_tui = read_degraded(
            &call,
            store.as_ref(),
            "d-closed-tui",
            TranscriptReadOptions::default(),
        );
        assert_eq!(closed_tui["kind"], "ok", "{closed_tui}");
        assert!(closed_tui.get("reason").is_none());
    }

    #[test]
    fn conflicting_window_refuses_mutually_exclusive_read_window_options() {
        let both_cursor = conflicting_window(Some(10), true, Some("c")).expect("conflict");
        assert_eq!(both_cursor.code.as_str(), "invalid_arguments");
        assert_eq!(
            both_cursor.details,
            Some(json!({ "field": "from_start", "conflicts_with": "cursor" }))
        );

        let start_limit = conflicting_window(Some(10), true, None).expect("conflict");
        assert_eq!(start_limit.code.as_str(), "invalid_arguments");
        assert_eq!(
            start_limit.details,
            Some(json!({ "field": "from_start", "conflicts_with": "limit" }))
        );

        let limit_cursor = conflicting_window(Some(10), false, Some("c")).expect("conflict");
        assert_eq!(limit_cursor.code.as_str(), "invalid_arguments");
        assert_eq!(
            limit_cursor.details,
            Some(json!({ "field": "limit", "conflicts_with": "cursor" }))
        );

        assert_eq!(conflicting_window(None, false, None), None);
        assert_eq!(conflicting_window(Some(10), false, None), None);
        assert_eq!(conflicting_window(None, true, None), None);
        assert_eq!(conflicting_window(None, false, Some("c")), None);
    }

    #[test]
    fn read_session_file_guards_entry_cursors_and_oversized_forward_reads_on_fallback() {
        use crate::thread::local_read_failure::MAX_TRANSCRIPT_BYTES;
        use crate::thread::read_cursor::{EntryCursor, encode_entry_cursor};

        let dir = tempfile::tempdir().expect("tempdir");
        let small = dir.path().join("small.jsonl");
        write_jsonl_messages(&small, "t-1", &[("user", "hello")]);
        let entry_cursor = encode_entry_cursor(&EntryCursor {
            before: "e2".to_owned(),
            floor: "e1".to_owned(),
            revision: "rev".to_owned(),
            window: None,
        });
        let stale = read_session_file(
            "t-1",
            Some("tui"),
            &small,
            TranscriptReadOptions {
                cursor: Some(&entry_cursor),
                ..TranscriptReadOptions::default()
            },
            Some(ThreadFileReadReason::HostBusy),
            None,
        );
        assert_eq!(stale["kind"], "error", "{stale}");
        assert_eq!(stale["error"]["code"], "cursor_stale");

        let large = dir.path().join("large.jsonl");
        let file = std::fs::File::create(&large).expect("create large");
        file.set_len(MAX_TRANSCRIPT_BYTES + 1).expect("set len");
        let oversized = read_session_file(
            "t-1",
            Some("tui"),
            &large,
            TranscriptReadOptions {
                from_start: true,
                ..TranscriptReadOptions::default()
            },
            Some(ThreadFileReadReason::HostBusy),
            None,
        );
        assert_eq!(oversized["kind"], "error", "{oversized}");
        assert_eq!(oversized["error"]["code"], "message_too_large");
        assert_eq!(
            oversized["error"]["details"]["reason"],
            "transcript_too_large"
        );
    }

    #[test]
    fn read_degraded_rejects_live_entry_cursors_as_stale() {
        use crate::thread::read_cursor::{EntryCursor, encode_entry_cursor};
        use crate::thread::store::{GatewayStoreOptions, create_gateway_store};

        let dir = tempfile::tempdir().expect("tempdir");
        let store = create_gateway_store(GatewayStoreOptions::new(
            dir.path().to_string_lossy().into_owned(),
        ))
        .expect("store");
        let file = dir.path().join("degraded-cursor.jsonl");
        write_jsonl_messages(&file, "d-closed", &[("user", "from file")]);
        let mut entry = book_entry("d-closed", None, "Closed");
        entry.status = ThreadStatus::Resumable;
        entry.liveness = ThreadStatus::Resumable;
        entry.session_path = Some(file.to_string_lossy().into_owned());
        let call = test_call(
            ThreadHostView::default(),
            vec![entry],
            ScriptedPort::new(Vec::new()),
            None,
        );
        for window in [None, Some(10)] {
            let cursor = encode_entry_cursor(&EntryCursor {
                before: "e2".to_owned(),
                floor: "e1".to_owned(),
                revision: "rev".to_owned(),
                window,
            });
            let answer = read_degraded(
                &call,
                store.as_ref(),
                "d-closed",
                TranscriptReadOptions {
                    cursor: Some(&cursor),
                    ..TranscriptReadOptions::default()
                },
            );
            assert_eq!(answer["kind"], "error", "{answer}");
            assert_eq!(answer["error"]["code"], "cursor_stale");
        }
    }

    #[test]
    fn read_thread_with_rejects_malformed_cursor_without_touching_host() {
        use crate::thread::store::{GatewayStoreOptions, create_gateway_store};

        let dir = tempfile::tempdir().expect("tempdir");
        let store = create_gateway_store(GatewayStoreOptions::new(
            dir.path().to_string_lossy().into_owned(),
        ))
        .expect("store");
        let view = live_view(vec![scoped_session("d-live")]);
        let port = ScriptedPort::new(Vec::new());
        let call = test_call(view.clone(), book_of(&view, &[], NOW), port.clone(), None);
        let logs = std::sync::Mutex::new(Vec::new());
        let record = |line: &str| logs.lock().expect("logs").push(line.to_owned());

        let answer = futures::executor::block_on(read_thread_with(
            &call,
            store.as_ref(),
            "d-live",
            false,
            ReadThreadOptions {
                cursor: Some("not-a-cursor"),
                on_read_failure: Some(&record),
                ..ReadThreadOptions::default()
            },
        ))
        .expect("malformed cursor");
        assert_eq!(answer["kind"], "error", "{answer}");
        assert_eq!(answer["error"]["code"], "cursor_invalid");
        assert!(port.sent_types().is_empty());
        assert_eq!(
            *logs.lock().expect("logs"),
            vec![
                "[thread-read] thread=d-live code=cursor_invalid reason=cursor_invalid".to_owned()
            ]
        );
    }

    #[test]
    fn read_thread_with_uses_paged_entries_tui_fallbacks_and_emits_read_failures() {
        use crate::thread::retired::retire_thread;
        use crate::thread::retired_failure::Retirement;
        use crate::thread::store::{GatewayStoreOptions, create_gateway_store};

        let dir = tempfile::tempdir().expect("tempdir");
        let store = create_gateway_store(GatewayStoreOptions::new(
            dir.path().to_string_lossy().into_owned(),
        ))
        .expect("store");
        let sessions_dir = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
        let tui_file = dir.path().join("tui.jsonl");
        write_jsonl_messages(
            &tui_file,
            "d-tui",
            &[("user", "first"), ("assistant", "second")],
        );
        let tui_path = tui_file.to_string_lossy().into_owned();

        // Retired local live thread refuses with target_retired and emits a diagnostic line.
        let retired_id = "d+1";
        retire_thread(
            &sessions_dir,
            retired_id,
            &Retirement {
                retired_at: 1_000,
                role: None,
                successor: None,
            },
        )
        .expect("retire");
        let retired_view = live_view(vec![scoped_session(retired_id)]);
        let retired_port = ScriptedPort::new(Vec::new());
        let retired_call = test_call(
            retired_view.clone(),
            book_of(&retired_view, &[], NOW),
            retired_port.clone(),
            Some(sessions_dir.clone()),
        );
        let logs = std::sync::Mutex::new(Vec::new());
        let record = |line: &str| logs.lock().expect("logs").push(line.to_owned());
        let retired_answer = futures::executor::block_on(read_thread_with(
            &retired_call,
            store.as_ref(),
            retired_id,
            false,
            ReadThreadOptions {
                on_read_failure: Some(&record),
                ..ReadThreadOptions::default()
            },
        ))
        .expect("retired result");
        assert_eq!(retired_answer["error"]["code"], "target_retired");
        assert!(retired_port.sent_types().is_empty());
        assert_eq!(
            *logs.lock().expect("logs"),
            vec!["[thread-read] thread=d%2B1 code=target_retired reason=target_retired".to_owned()]
        );

        // TUI busy_turn fast path reads the file without touching the socket.
        let busy_tui = ThreadHostSession::from_listing(
            &json!({
                "sessionId": "d-tui",
                "durableSessionId": "d-tui",
                "sessionPath": tui_path,
                "cwd": ROOT,
                "status": "open",
                "busyTurn": true,
            }),
            "/run/t-1.sock",
            GatewayEndpointKind::Tui,
            &[],
        )
        .expect("busy tui");
        let busy_view = live_view(vec![busy_tui]);
        let busy_port = ScriptedPort::new(Vec::new());
        let busy_call = test_call(
            busy_view.clone(),
            book_of(&busy_view, &[], NOW),
            busy_port.clone(),
            None,
        );
        let busy_answer = futures::executor::block_on(read_thread_with(
            &busy_call,
            store.as_ref(),
            "d-tui",
            false,
            ReadThreadOptions::default(),
        ))
        .expect("busy fallback");
        assert_eq!(busy_answer["kind"], "ok", "{busy_answer}");
        assert_eq!(busy_answer["source"], "session_jsonl");
        assert_eq!(busy_answer["reason"], "host_busy");
        assert_eq!(busy_answer["items"][1]["content"], "\"second\"");
        assert!(busy_port.sent_types().is_empty());

        // TUI FileTail cursor fast path keeps paging the file without calling the socket.
        let first_file_page = read_session_file(
            "d-tui",
            Some("tui"),
            &tui_file,
            TranscriptReadOptions {
                max_bytes: Some(1),
                ..TranscriptReadOptions::default()
            },
            Some(ThreadFileReadReason::HostBusy),
            None,
        );
        let file_cursor = first_file_page["next_cursor"]
            .as_str()
            .expect("file tail cursor")
            .to_owned();
        let idle_tui = ThreadHostSession::from_listing(
            &json!({
                "sessionId": "d-tui",
                "durableSessionId": "d-tui",
                "sessionPath": tui_path,
                "cwd": ROOT,
                "status": "open",
            }),
            "/run/t-1.sock",
            GatewayEndpointKind::Tui,
            &[],
        )
        .expect("idle tui");
        let idle_view = live_view(vec![idle_tui]);
        let cursor_port = ScriptedPort::new(Vec::new());
        let cursor_call = test_call(
            idle_view.clone(),
            book_of(&idle_view, &[], NOW),
            cursor_port.clone(),
            None,
        );
        let file_cursor_answer = futures::executor::block_on(read_thread_with(
            &cursor_call,
            store.as_ref(),
            "d-tui",
            false,
            ReadThreadOptions {
                cursor: Some(&file_cursor),
                ..ReadThreadOptions::default()
            },
        ))
        .expect("file cursor fallback");
        assert_eq!(file_cursor_answer["kind"], "ok", "{file_cursor_answer}");
        assert_eq!(file_cursor_answer["source"], "session_jsonl");
        assert_eq!(file_cursor_answer["reason"], "file_cursor");
        assert_eq!(file_cursor_answer["items"][0]["content"], "\"first\"");
        assert!(cursor_port.sent_types().is_empty());

        // TUI request_timeout falls back to the file with reason host_not_answering.
        let timeout_port = ScriptedPort::new(vec![Err("thread RPC request timed out".to_owned())]);
        let timeout_call = test_call(
            idle_view.clone(),
            book_of(&idle_view, &[], NOW),
            timeout_port.clone(),
            None,
        );
        let timeout_answer = futures::executor::block_on(read_thread_with(
            &timeout_call,
            store.as_ref(),
            "d-tui",
            false,
            ReadThreadOptions::default(),
        ))
        .expect("timeout fallback");
        assert_eq!(timeout_answer["kind"], "ok", "{timeout_answer}");
        assert_eq!(timeout_answer["source"], "session_jsonl");
        assert_eq!(timeout_answer["reason"], "host_not_answering");
        assert_eq!(timeout_port.sent_types(), vec!["get_entries"]);

        // Paged get_entries succeeds and an entry cursor fails cursor_stale when get_entries becomes unsupported.
        let paged_view = live_view(vec![scoped_session("d-paged")]);
        let paged_port = ScriptedPort::new(vec![
            Ok(json!({
                "success": true,
                "data": {
                    "entries": [
                        { "id": "e1", "parentId": null, "type": "message", "message": { "role": "user", "content": "first" } },
                        { "id": "e2", "parentId": "e1", "type": "message", "message": { "role": "assistant", "content": "second" } }
                    ],
                    "leafId": "e2",
                    "hasMore": false
                }
            })),
            Ok(json!({ "success": true, "data": {} })),
        ]);
        let paged_call = test_call(
            paged_view.clone(),
            book_of(&paged_view, &[], NOW),
            paged_port.clone(),
            None,
        );
        let paged_answer = futures::executor::block_on(read_thread_with(
            &paged_call,
            store.as_ref(),
            "d-paged",
            false,
            ReadThreadOptions {
                limit: Some(2),
                max_bytes: Some(1),
                ..ReadThreadOptions::default()
            },
        ))
        .expect("paged read");
        assert_eq!(paged_answer["kind"], "ok", "{paged_answer}");
        assert_eq!(paged_answer["source"], "live_host");
        assert_eq!(paged_answer["truncated"], true);
        assert_eq!(paged_answer["items"][0]["content"], "\"second\"");
        let entry_cursor = paged_answer["next_cursor"]
            .as_str()
            .expect("entry cursor")
            .to_owned();
        assert!(is_entry_cursor(&entry_cursor));
        assert_eq!(paged_port.sent_types(), vec!["get_entries", "get_state"]);

        let unsupported_port = ScriptedPort::new(vec![Ok(
            json!({ "success": false, "error": "unsupported" }),
        )]);
        let unsupported_call = test_call(
            paged_view.clone(),
            book_of(&paged_view, &[], NOW),
            unsupported_port.clone(),
            None,
        );
        logs.lock().expect("logs").clear();
        let stale_answer = futures::executor::block_on(read_thread_with(
            &unsupported_call,
            store.as_ref(),
            "d-paged",
            false,
            ReadThreadOptions {
                cursor: Some(&entry_cursor),
                on_read_failure: Some(&record),
                ..ReadThreadOptions::default()
            },
        ))
        .expect("stale cursor");
        assert_eq!(stale_answer["error"]["code"], "cursor_stale");
        assert_eq!(unsupported_port.sent_types(), vec!["get_entries"]);
        assert_eq!(
            *logs.lock().expect("logs"),
            vec!["[thread-read] thread=d-paged code=cursor_stale reason=cursor_stale".to_owned()]
        );
    }

    #[test]
    fn read_thread_with_refuses_retired_inactive_thread_and_validates_window_bounds() {
        use crate::thread::retired::retire_thread;
        use crate::thread::retired_failure::Retirement;
        use crate::thread::store::{GatewayStoreOptions, create_gateway_store};

        let dir = tempfile::tempdir().expect("tempdir");
        let sessions_dir = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).expect("mkdir sessions");
        let store = create_gateway_store(GatewayStoreOptions::new(
            dir.path().to_string_lossy().into_owned(),
        ))
        .expect("store");
        let file = dir.path().join("inactive.jsonl");
        write_jsonl_messages(&file, "d-retired-inactive", &[("user", "secret")]);

        let mut entry = book_entry("d-retired-inactive", None, "Inactive");
        entry.cwd = ROOT.into();
        entry.status = ThreadStatus::Resumable;
        entry.liveness = ThreadStatus::Resumable;
        entry.session_path = Some(file.to_string_lossy().into_owned());
        let call = test_call(
            ThreadHostView::default(),
            vec![entry],
            ScriptedPort::new(Vec::new()),
            Some(sessions_dir.clone()),
        );

        retire_thread(
            &sessions_dir,
            "d-retired-inactive",
            &Retirement {
                retired_at: 1_000,
                role: None,
                successor: None,
            },
        )
        .expect("retire inactive thread");

        let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = std::sync::Arc::clone(&logs);
        let record = move |line: &str| sink.lock().expect("logs").push(line.to_owned());

        let answer = futures::executor::block_on(read_thread_with(
            &call,
            store.as_ref(),
            "d-retired-inactive",
            false,
            ReadThreadOptions {
                on_read_failure: Some(&record),
                ..ReadThreadOptions::default()
            },
        ))
        .expect("retired inactive refusal");
        assert_eq!(answer["kind"], "error", "{answer}");
        assert_eq!(answer["error"]["code"], "target_retired");
        assert_eq!(logs.lock().expect("logs").len(), 1);
        assert!(logs.lock().expect("logs")[0].contains("target_retired"));

        let zero_limit = futures::executor::block_on(read_thread_with(
            &call,
            store.as_ref(),
            "d-retired-inactive",
            false,
            ReadThreadOptions {
                limit: Some(0),
                ..ReadThreadOptions::default()
            },
        ))
        .expect("zero limit");
        assert_eq!(zero_limit["error"]["code"], "invalid_arguments");

        let zero_bytes = futures::executor::block_on(read_thread_with(
            &call,
            store.as_ref(),
            "d-retired-inactive",
            false,
            ReadThreadOptions {
                max_bytes: Some(0),
                ..ReadThreadOptions::default()
            },
        ))
        .expect("zero bytes");
        assert_eq!(zero_bytes["error"]["code"], "invalid_arguments");

        let huge_bytes = futures::executor::block_on(read_thread_with(
            &call,
            store.as_ref(),
            "d-retired-inactive",
            false,
            ReadThreadOptions {
                max_bytes: Some(THREAD_READ_MAX_BYTES as u64 + 1),
                ..ReadThreadOptions::default()
            },
        ))
        .expect("huge bytes");
        assert_eq!(huge_bytes["error"]["code"], "message_too_large");
    }
}
