//! Port of senpi packages/agent/src/harness/session/jsonl/storage.ts.

use std::collections::BTreeMap;
use std::sync::Arc;

use maho_ai::types::BoxFuture;

use crate::harness::context::Context;
use crate::harness::session::in_memory_storage_state::InMemoryStorageState;
use crate::harness::session::session::{SessionError, SessionErrorKind};
use crate::harness::session::types::{
    CommitResult, Entry, EntryScan, EntryStructure, NewUsageRow, SessionStats, Storage,
    StorageBranchScan, UsageRow, UsageScan, Write,
};
use crate::harness::session::values::{
    ListElement, ListReadOptions, StoredValue, Value, ValueList,
};
use crate::harness::types::FileSystem;

use super::io::{
    file_value, parse_jsonl_transaction, publish_file_atomically, publish_jsonl, read_jsonl_header,
    serialize_jsonl_transaction,
};
use super::legacy_v3::LegacyV3Source;
use super::line_byte_ranges::LineByteRanges;
use super::types::{JSONL_STORAGE_VERSION, JsonlStorageHeader, JsonlStorageOptions};

fn split_complete_lines(content: &str) -> (Vec<&str>, bool) {
    if let Some(body) = content.strip_suffix('\n') {
        return (body.split('\n').collect(), false);
    }
    match content.rfind('\n') {
        None => (Vec::new(), true),
        Some(last_newline) => (content[..last_newline].split('\n').collect(), true),
    }
}

#[derive(Clone)]
#[allow(clippy::large_enum_variant)] // Keep the normalized legacy source inline to match the ported storage backing.
enum JsonlBacking {
    V4,
    V3(LegacyV3Source),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StorageLifecycle {
    Open,
    Closing,
    Closed,
}

/// JSONL storage backed by an injected filesystem capability.
pub struct JsonlStorage {
    file_system: Arc<dyn FileSystem>,
    path: String,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    header: JsonlStorageHeader,
    /// senpi#7445 (ledger row 169): where each line of the file sits, as byte offsets from the file's
    /// first byte, so one entry's body can be fetched by byte range instead of the session holding every
    /// long string resident. Kept true as this storage appends.
    line_ranges: std::sync::Mutex<LineByteRanges>,
    backing: std::sync::Mutex<JsonlBacking>,
    state: std::sync::Mutex<InMemoryStorageState>,
    lifecycle: std::sync::Mutex<StorageLifecycle>,
    close_lock: tokio::sync::Mutex<()>,
}

impl JsonlStorage {
    fn now(&self) -> i64 {
        (self.now)()
    }

    fn is_open(&self) -> bool {
        *self.lifecycle.lock().expect("jsonl lifecycle") == StorageLifecycle::Open
    }

    fn closed_error() -> SessionError {
        SessionError::new(SessionErrorKind::Closed, "JsonlStorage is closed")
    }

    pub fn header(&self) -> &JsonlStorageHeader {
        &self.header
    }

    /// senpi#7445 (ledger row 169): where each line of the file sits, with byte offsets from the file's
    /// first byte, so a caller can fetch one entry's body by byte range from the file instead of the
    /// session holding every long string resident. Covers the file as opened plus every line this
    /// storage has appended since.
    pub fn line_byte_ranges(&self) -> LineByteRanges {
        self.line_ranges.lock().expect("jsonl line ranges").clone()
    }

    /// The text of line `index` read back from the file, when the index covers it.
    ///
    /// The read is the whole file through the injected filesystem: the basis of every offset is that
    /// file's first byte, and no partial-read capability exists here. What stays small is what the
    /// session holds - an index of ranges - not the read a caller asks for.
    pub async fn line_text(
        &self,
        index: usize,
        context: &Context,
    ) -> Result<Option<String>, SessionError> {
        let range = {
            let ranges = self.line_ranges.lock().expect("jsonl line ranges");
            ranges.get(index)
        };
        let Some(range) = range else {
            return Ok(None);
        };
        let content = self
            .file_system
            .read_text_file(&self.path, context)
            .await
            .map_err(|error| {
                SessionError::new(
                    SessionErrorKind::Io,
                    format!(
                        "Failed to read JSONL storage {}: {}",
                        self.path, error.message
                    ),
                )
            })?;
        Ok(content.get(range).map(str::to_owned))
    }

    pub fn is_legacy_v3(&self) -> bool {
        matches!(
            *self.backing.lock().expect("jsonl backing"),
            JsonlBacking::V3(_)
        )
    }

    pub async fn create(
        options: JsonlStorageOptions,
        header: JsonlStorageHeader,
        initial_writes: Vec<Write>,
        context: &Context,
    ) -> Result<JsonlStorage, SessionError> {
        let storage = JsonlStorage {
            file_system: options.file_system.clone(),
            path: options.path.clone(),
            now: options.now.clone().unwrap_or_else(default_now),
            header: header.clone(),
            line_ranges: std::sync::Mutex::new(LineByteRanges::default()),
            backing: std::sync::Mutex::new(JsonlBacking::V4),
            state: std::sync::Mutex::new(InMemoryStorageState::new()),
            lifecycle: std::sync::Mutex::new(StorageLifecycle::Open),
            close_lock: tokio::sync::Mutex::new(()),
        };
        let prepared = {
            let state = storage.state.lock().expect("jsonl state");
            state.prepare_commit(initial_writes, storage.now())?
        };
        let writes = prepared.writes.clone();
        let publish_context = context.clone();
        publish_jsonl(
            options.file_system.clone(),
            options.path.clone(),
            &header,
            &publish_context,
            Arc::new(move |append| {
                let writes = writes.clone();
                Box::pin(async move {
                    if !writes.is_empty() {
                        append(writes).await?;
                    }
                    Ok(())
                })
            }),
        )
        .await?;
        storage
            .state
            .lock()
            .expect("jsonl state")
            .apply_validated(&prepared.writes);
        // senpi#7445 (ledger row 169): index the file this call just published, on the same basis a load
        // uses (byte offsets from its first byte), so a line written at create time is addressable too.
        let published = storage
            .file_system
            .read_text_file(&storage.path, context)
            .await
            .map_err(|error| {
                SessionError::new(
                    SessionErrorKind::Io,
                    format!(
                        "Failed to read JSONL storage {}: {}",
                        storage.path, error.message
                    ),
                )
            })?;
        *storage.line_ranges.lock().expect("jsonl line ranges") = LineByteRanges::of(&published);
        Ok(storage)
    }

    pub async fn open(
        options: JsonlStorageOptions,
        context: &Context,
    ) -> Result<JsonlStorage, SessionError> {
        let reader = file_value(
            options
                .file_system
                .open_text_line_reader(&options.path, context)
                .await,
            &format!("Failed to read JSONL storage {}", options.path),
        )?;
        let parsed = read_jsonl_header(reader.as_ref(), &options.path, context).await;
        reader.close(context).await;
        let parsed = parsed?;
        match parsed {
            super::codec::JsonlParsedSessionHeader::V4(header) => {
                Self::open_v4(options, header, context).await
            }
            super::codec::JsonlParsedSessionHeader::V3Legacy(_) => {
                Self::open_legacy_v3(options, context).await
            }
        }
    }

    async fn open_legacy_v3(
        options: JsonlStorageOptions,
        context: &Context,
    ) -> Result<JsonlStorage, SessionError> {
        let source =
            LegacyV3Source::read(options.file_system.clone(), &options.path, context).await?;
        let mut header = source.header.clone();
        header.next_seq = Some(source.next_seq);
        let storage = JsonlStorage {
            file_system: options.file_system.clone(),
            path: options.path.clone(),
            now: options.now.clone().unwrap_or_else(default_now),
            header,
            line_ranges: std::sync::Mutex::new(LineByteRanges::default()),
            backing: std::sync::Mutex::new(JsonlBacking::V3(source.clone())),
            state: std::sync::Mutex::new(InMemoryStorageState::new()),
            lifecycle: std::sync::Mutex::new(StorageLifecycle::Open),
            close_lock: tokio::sync::Mutex::new(()),
        };
        for write in source.writes(context.clone(), None).await? {
            storage.replay_committed(&[write])?;
        }
        Ok(storage)
    }

    async fn open_v4(
        options: JsonlStorageOptions,
        header: JsonlStorageHeader,
        context: &Context,
    ) -> Result<JsonlStorage, SessionError> {
        let content = file_value(
            options
                .file_system
                .read_text_file(&options.path, context)
                .await,
            &format!("Failed to read JSONL storage {}", options.path),
        )?;
        let (lines, torn) = split_complete_lines(&content);
        // senpi#7445 (ledger row 169): index where each line of the file sits, in byte offsets from the
        // file's first byte, so a later read can fetch one entry's body by range instead of the session
        // holding every long string resident.
        let line_ranges = LineByteRanges::of(&content);
        if header.storage_version != JSONL_STORAGE_VERSION {
            return Err(SessionError::new(
                SessionErrorKind::Io,
                format!(
                    "Session {} uses unsupported storage version {}",
                    header.id, header.storage_version
                ),
            ));
        }
        let storage = JsonlStorage {
            file_system: options.file_system.clone(),
            path: options.path.clone(),
            now: options.now.clone().unwrap_or_else(default_now),
            header: header.clone(),
            line_ranges: std::sync::Mutex::new(line_ranges),
            backing: std::sync::Mutex::new(JsonlBacking::V4),
            state: std::sync::Mutex::new(InMemoryStorageState::new()),
            lifecycle: std::sync::Mutex::new(StorageLifecycle::Open),
            close_lock: tokio::sync::Mutex::new(()),
        };
        for (index, line) in lines.iter().enumerate().skip(1) {
            let writes = parse_jsonl_transaction(line).map_err(|_| {
                SessionError::new(
                    SessionErrorKind::Io,
                    format!("Invalid JSONL storage {}: line {}", options.path, index + 1),
                )
            })?;
            storage.replay_committed(&writes)?;
        }
        if let Some(next_seq) = header.next_seq {
            storage
                .state
                .lock()
                .expect("jsonl state")
                .advance_next_seq(next_seq)?;
        }
        if torn {
            let content = format!("{}\n", lines.join("\n"));
            let file_system = options.file_system.clone();
            let path = options.path.clone();
            publish_file_atomically(
                file_system,
                path,
                context,
                Arc::new(move |append| {
                    let content = content.clone();
                    Box::pin(async move { append(content).await })
                }),
            )
            .await?;
        }
        Ok(storage)
    }

    fn replay_committed(
        &self,
        writes: &[crate::harness::session::commit::CommittedWrite],
    ) -> Result<(), SessionError> {
        let mut state = self.state.lock().expect("jsonl state");
        state.validate_committed(writes)?;
        state.apply_validated(writes);
        Ok(())
    }

    async fn apply_commit(
        &self,
        writes: Vec<Write>,
        context: &Context,
    ) -> Result<CommitResult, SessionError> {
        if !writes.is_empty() {
            let source = {
                let backing = self.backing.lock().expect("jsonl backing");
                match &*backing {
                    JsonlBacking::V4 => None,
                    JsonlBacking::V3(source) => Some(source.clone()),
                }
            };
            if let Some(source) = source {
                return self.upgrade_legacy_v3_to_v4(source, writes, context).await;
            }
        }
        let prepared = {
            let state = self.state.lock().expect("jsonl state");
            state.prepare_commit(writes, self.now())?
        };
        if !prepared.writes.is_empty() {
            let line = format!("{}\n", serialize_jsonl_transaction(&prepared.writes));
            file_value(
                self.file_system
                    .append_file(&self.path, line.as_bytes(), context)
                    .await,
                &format!("Failed to append JSONL storage {}", self.path),
            )?;
            // senpi#7445 review (ledger row 169): the index follows the writer, so an entry appended after
            // the load is addressable on exactly the basis the loaded lines are: byte offsets from the
            // file's first byte, the new line starting where the covered bytes end.
            self.line_ranges
                .lock()
                .expect("jsonl line ranges")
                .append_line(line.len());
        }
        let stats = self
            .state
            .lock()
            .expect("jsonl state")
            .apply_validated(&prepared.writes);
        Ok(CommitResult {
            first_seq: prepared.result.first_seq,
            seqs: prepared.result.seqs,
            timestamp: prepared.result.timestamp,
            stats,
        })
    }

    async fn upgrade_legacy_v3_to_v4(
        &self,
        source: LegacyV3Source,
        caller_writes: Vec<Write>,
        context: &Context,
    ) -> Result<CommitResult, SessionError> {
        let timestamp = self.now();
        let adjustment = crate::harness::session::commit::insert_usage(NewUsageRow {
            id: maho_ai::utils::uuid::uuidv7(Some(timestamp as f64))
                .map_err(|error| SessionError::new(SessionErrorKind::Io, error.to_string()))?,
            usage: source.imported_usage,
            entry_id: None,
            adjustment: true,
            details: Some(serde_json::json!({"source": "v3-import"})),
        });
        let prepared = {
            let state = self.state.lock().expect("jsonl state");
            state.prepare_commit(
                std::iter::once(adjustment).chain(caller_writes).collect(),
                timestamp,
            )?
        };
        let next_seq = prepared.result.first_seq + prepared.writes.len() as i64;
        let mut upgraded_header = self.header.clone();
        upgraded_header.next_seq = Some(next_seq);
        let legacy_writes = source.writes(context.clone(), None).await?;
        let publish_context = context.clone();
        let committed_writes = prepared.writes.clone();
        let publish_writes = committed_writes.clone();
        publish_jsonl(
            self.file_system.clone(),
            self.path.clone(),
            &upgraded_header,
            &publish_context,
            Arc::new(move |append| {
                let legacy_writes = legacy_writes.clone();
                let prepared_writes = publish_writes.clone();
                Box::pin(async move {
                    for write in legacy_writes.iter().cloned() {
                        append(vec![write]).await?;
                    }
                    append(prepared_writes).await
                })
            }),
        )
        .await?;
        let stats = self
            .state
            .lock()
            .expect("jsonl state")
            .apply_validated(&committed_writes);
        // The upgrade rewrote the file from its header, so the old index no longer names this file's lines.
        // Rebuild it from the file that now exists, on the same basis as a load: offsets from its first byte.
        let rewritten = self
            .file_system
            .read_text_file(&self.path, context)
            .await
            .map_err(|error| {
                SessionError::new(
                    SessionErrorKind::Io,
                    format!(
                        "Failed to read JSONL storage {}: {}",
                        self.path, error.message
                    ),
                )
            })?;
        *self.line_ranges.lock().expect("jsonl line ranges") = LineByteRanges::of(&rewritten);
        *self.backing.lock().expect("jsonl backing") = JsonlBacking::V4;
        Ok(CommitResult {
            first_seq: prepared.result.first_seq + 1,
            seqs: prepared.result.seqs.into_iter().skip(1).collect(),
            timestamp: prepared.result.timestamp,
            stats,
        })
    }

    /// Capture the first sequence a later source commit would use.
    pub async fn capture_fork_next_seq(&self, _context: &Context) -> Result<i64, SessionError> {
        if !self.is_open() {
            return Err(Self::closed_error());
        }
        Ok(self.state.lock().expect("jsonl state").get_next_seq())
    }
}

fn default_now() -> Arc<dyn Fn() -> i64 + Send + Sync> {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or_default()
    })
}

impl Storage for JsonlStorage {
    fn commit<'a>(
        &'a self,
        writes: Vec<Write>,
        context: &'a Context,
    ) -> BoxFuture<'a, Result<CommitResult, SessionError>> {
        Box::pin(async move {
            if !self.is_open() {
                return Err(Self::closed_error());
            }
            self.apply_commit(writes, context).await
        })
    }

    fn get_entries<'a>(
        &'a self,
        ids: Vec<String>,
        _context: &'a Context,
    ) -> BoxFuture<'a, Result<BTreeMap<String, Entry>, SessionError>> {
        Box::pin(async move {
            if !self.is_open() {
                return Err(Self::closed_error());
            }
            Ok(self.state.lock().expect("jsonl state").get_entries(&ids))
        })
    }

    fn get_value<'a>(
        &'a self,
        address: &'a Value,
        _context: &'a Context,
    ) -> BoxFuture<'a, Result<Option<StoredValue>, SessionError>> {
        Box::pin(async move {
            if !self.is_open() {
                return Err(Self::closed_error());
            }
            Ok(self.state.lock().expect("jsonl state").get_value(address))
        })
    }

    fn scan_values<'a>(
        &'a self,
        prefix: &'a Value,
        _context: &'a Context,
    ) -> BoxFuture<'a, Result<Vec<StoredValue>, SessionError>> {
        Box::pin(async move {
            if !self.is_open() {
                return Err(Self::closed_error());
            }
            Ok(self.state.lock().expect("jsonl state").scan_values(prefix))
        })
    }

    fn read_list<'a>(
        &'a self,
        address: &'a ValueList,
        options: Option<ListReadOptions>,
        _context: &'a Context,
    ) -> BoxFuture<'a, Result<Vec<ListElement>, SessionError>> {
        Box::pin(async move {
            if !self.is_open() {
                return Err(Self::closed_error());
            }
            self.state
                .lock()
                .expect("jsonl state")
                .read_list(address, options)
        })
    }

    fn scan_branch<'a>(
        &'a self,
        query: StorageBranchScan,
        _context: &'a Context,
    ) -> BoxFuture<'a, Result<Vec<Entry>, SessionError>> {
        Box::pin(async move {
            if !self.is_open() {
                return Err(Self::closed_error());
            }
            self.state.lock().expect("jsonl state").scan_branch(&query)
        })
    }

    fn scan_branch_structure<'a>(
        &'a self,
        query: StorageBranchScan,
        _context: &'a Context,
    ) -> BoxFuture<'a, Result<Vec<EntryStructure>, SessionError>> {
        Box::pin(async move {
            if !self.is_open() {
                return Err(Self::closed_error());
            }
            self.state
                .lock()
                .expect("jsonl state")
                .scan_branch_structure(&query)
        })
    }

    fn scan_entries<'a>(
        &'a self,
        query: EntryScan,
        _context: &'a Context,
    ) -> BoxFuture<'a, Result<Vec<Entry>, SessionError>> {
        Box::pin(async move {
            if !self.is_open() {
                return Err(Self::closed_error());
            }
            Ok(self.state.lock().expect("jsonl state").scan_entries(&query))
        })
    }

    fn scan_usage<'a>(
        &'a self,
        query: UsageScan,
        _context: &'a Context,
    ) -> BoxFuture<'a, Result<Vec<UsageRow>, SessionError>> {
        Box::pin(async move {
            if !self.is_open() {
                return Err(Self::closed_error());
            }
            Ok(self.state.lock().expect("jsonl state").scan_usage(&query))
        })
    }

    fn get_stats<'a>(
        &'a self,
        _context: &'a Context,
    ) -> BoxFuture<'a, Result<SessionStats, SessionError>> {
        Box::pin(async move {
            if !self.is_open() {
                return Err(Self::closed_error());
            }
            Ok(self.state.lock().expect("jsonl state").get_stats())
        })
    }

    fn close<'a>(&'a self, _context: &'a Context) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let _guard = self.close_lock.lock().await;
            if *self.lifecycle.lock().expect("jsonl lifecycle") == StorageLifecycle::Closed {
                return;
            }
            *self.lifecycle.lock().expect("jsonl lifecycle") = StorageLifecycle::Closing;
            *self.lifecycle.lock().expect("jsonl lifecycle") = StorageLifecycle::Closed;
        })
    }
}

pub type JsonlStorageHandle = Arc<JsonlStorage>;

pub type JsonlUsageRow = UsageRow;

pub type JsonlNewUsageRow = NewUsageRow;
