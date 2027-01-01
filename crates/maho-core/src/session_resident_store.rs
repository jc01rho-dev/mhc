//! Port of senpi packages/coding-agent/src/core/session-resident-store.ts.
//!
//! Large strings reachable from a session entry are replaced by a content-hash token and kept
//! resident (or spilled to a blob directory) so the in-memory mirror stays small. The JSONL file
//! remains the authority for every entry: materialize() rehydrates from the resident map, then the
//! blob directory, and otherwise leaves the token for the caller's JSONL recovery.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use indexmap::IndexMap;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::session_resident_store_size::{ResidentStoreSize, string_representation_bytes};

const RESIDENT_STRING_MIN_BYTES: usize = 32 * 1024;
/// No owner tokenizes a shorter string, so `restore` does not hash it (senpi#1631).
const RESTORABLE_STRING_MIN_LENGTH: usize = 1024;
const DEFAULT_RESIDENT_STRING_BUDGET_BYTES: usize = 64 * 1024 * 1024;
/// Starts a token that carries a packed JSON value itself instead of a content hash. Its random part
/// is new in every process and is never written out, so a text from a session file, a person or a
/// tool that reads like such a token is still only a text.
static PACKED_JSON_PREFIX: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{RESIDENT_STRING_PREFIX}json:{}:",
        uuid::Uuid::new_v4().simple()
    )
});
/// Shared with extensions, whose resident-form keep predicates must recognize a token.
pub use maho_ext_api::RESIDENT_STRING_PREFIX;
pub(crate) use maho_ext_api::contains_resident_token;

pub type BlobsDirProvider = Arc<dyn Fn() -> Option<String> + Send + Sync>;
pub type MissingStringCallback<'a> = &'a dyn Fn(&str) -> Option<String>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResidentStoreStats {
    pub blob_count: usize,
    pub blob_bytes: usize,
    pub evicted_count: usize,
    pub evicted_bytes: usize,
}

#[derive(Clone)]
pub struct ResidentStringStore {
    inner: Arc<Mutex<ResidentStoreInner>>,
    /// Held across a whole spill (including its blob writes, which run outside `inner`) and across
    /// every removal of the blob directory, so a directory is never removed under a running spill
    /// and a spill never writes into a directory removed after it started. Order: this, then
    /// `inner`.
    spill_lock: Arc<Mutex<()>>,
    max_bytes: usize,
    blobs_dir: Option<BlobsDirProvider>,
}

struct ResidentStoreInner {
    // PERF-DIVERGENCE(senpi session-resident-store.ts): upstream keeps plain strings; the port
    // shares each text behind an Arc so a spill can write it outside the store lock while it stays
    // resident for concurrent readers. Same texts.
    strings: IndexMap<String, Arc<String>>,
    bytes: usize,
    utf8_bytes: usize,
    evicted_count: usize,
    evicted_bytes: usize,
    /// Ids whose blob file this store wrote, or found already written, in `spilled_dir`. Reset
    /// with the directory: by `clear`, `release_blobs`, a different resolved directory, or a
    /// directory that no longer exists when a spill or absorb starts.
    spilled: HashSet<String>,
    spilled_dir: Option<String>,
    /// Moved by every reset of the store or its blob directory; a `SpillTicket` from before a move
    /// no longer spills.
    epoch: u64,
}

/// What a spill started later must still find: the store's epoch and blob directory when the
/// ticket was taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpillTicket {
    epoch: u64,
    dir: Option<String>,
}

/// Distinguishes concurrent writers' temp files: a spill writes outside the store lock, so it can
/// race the budget eviction (or another store on the same directory) for the same id.
static BLOB_TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
pub(crate) type SpillWriteHook = Box<dyn FnMut(&str)>;

#[cfg(test)]
thread_local! {
    /// Runs on the spilling thread before each blob file a spill writes, outside every store lock,
    /// with the id about to be written.
    pub(crate) static BEFORE_SPILL_WRITE: std::cell::RefCell<Option<SpillWriteHook>> =
        const { std::cell::RefCell::new(None) };
}

impl std::fmt::Debug for ResidentStringStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ResidentStringStore")
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

impl Default for ResidentStringStore {
    fn default() -> Self {
        Self::new(ResidentStringStoreOptions::default())
    }
}

#[derive(Clone, Default)]
pub struct ResidentStringStoreOptions {
    pub max_bytes: Option<usize>,
    pub blobs_dir: Option<BlobsDirProvider>,
}

impl ResidentStringStore {
    pub fn new(options: ResidentStringStoreOptions) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ResidentStoreInner {
                strings: IndexMap::new(),
                bytes: 0,
                utf8_bytes: 0,
                evicted_count: 0,
                evicted_bytes: 0,
                spilled: HashSet::new(),
                spilled_dir: None,
                epoch: 0,
            })),
            spill_lock: Arc::new(Mutex::new(())),
            max_bytes: options
                .max_bytes
                .unwrap_or(DEFAULT_RESIDENT_STRING_BUDGET_BYTES),
            blobs_dir: options.blobs_dir,
        }
    }

    pub fn configure_blobs_dir(&mut self, provider: Option<BlobsDirProvider>) {
        self.blobs_dir = provider;
    }

    pub fn clear(&self) {
        let _spilling = self.lock_spill();
        let dir = self.resolved_blobs_dir();
        self.reset_in_memory();
        if let Some(dir) = dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    pub fn clear_in_memory(&self) {
        let _spilling = self.lock_spill();
        self.reset_in_memory();
    }

    fn reset_in_memory(&self) {
        let mut inner = self.inner.lock().expect("resident store lock");
        inner.strings = IndexMap::new();
        inner.bytes = 0;
        inner.utf8_bytes = 0;
        inner.evicted_count = 0;
        inner.evicted_bytes = 0;
        forget_spilled(&mut inner);
    }

    /// The blob directory is going away (or no longer belongs to this store's session): forget
    /// which ids it holds, make every outstanding `SpillTicket` stale, and remove `remove` when
    /// given. Waits for a running spill, so the removal never races its writes.
    pub fn release_blobs(&self, remove: Option<&str>) {
        let _spilling = self.lock_spill();
        forget_spilled(&mut self.inner.lock().expect("resident store lock"));
        if let Some(dir) = remove {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn lock_spill(&self) -> MutexGuard<'_, ()> {
        self.spill_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The state `spill_resident_with_ticket` checks before it writes anything.
    pub fn spill_ticket(&self) -> SpillTicket {
        let dir = self.resolved_blobs_dir();
        let inner = self.inner.lock().expect("resident store lock");
        SpillTicket {
            epoch: inner.epoch,
            dir,
        }
    }

    /// Spill every resident string to the backing directory, keeping the backing for hydration.
    pub fn spill_resident(&self) {
        self.spill(None);
    }

    /// `spill_resident`, unless the store was cleared, its blob directory released, or the
    /// directory changed since `ticket` was taken; then nothing is spilled and this returns false.
    pub fn spill_resident_with_ticket(&self, ticket: &SpillTicket) -> bool {
        self.spill(Some(ticket))
    }

    // PERF-DIVERGENCE(senpi session-resident-store.ts): upstream deletes every resident entry
    // after writing its blob (writeFileSync skips nothing). The port takes the batch under the
    // store lock, writes it outside that lock (creating the directory once, and skipping ids it
    // already wrote to this directory, which upstream rewrites in place), then drops the written
    // strings from the map in one pass. Until its blob is written a string stays resident, so a
    // concurrent read still resolves it; a failed write leaves it resident in the same relative
    // order as before. Each written or already-written string counts as evicted once, as before.
    fn spill(&self, ticket: Option<&SpillTicket>) -> bool {
        let _spilling = self.lock_spill();
        let dir = self.resolved_blobs_dir();
        let mut inner = self.inner.lock().expect("resident store lock");
        if let Some(ticket) = ticket
            && (ticket.epoch != inner.epoch || ticket.dir != dir)
        {
            return false;
        }
        let Some(dir) = dir else {
            return true;
        };
        validate_spilled(&mut inner, &dir);
        let pending: Vec<(String, Option<Arc<String>>)> = inner
            .strings
            .iter()
            .map(|(id, text)| {
                let on_disk = inner.spilled.contains(id);
                (id.clone(), (!on_disk).then(|| Arc::clone(text)))
            })
            .collect();
        drop(inner);
        if pending.is_empty() {
            return true;
        }
        let dir_ready =
            pending.iter().all(|(_, text)| text.is_none()) || std::fs::create_dir_all(&dir).is_ok();
        let mut written: HashSet<String> = HashSet::with_capacity(pending.len());
        let mut newly_written: Vec<String> = Vec::new();
        for (id, text) in pending {
            match text {
                None => {
                    written.insert(id);
                }
                Some(text) => {
                    #[cfg(test)]
                    BEFORE_SPILL_WRITE.with(|slot| {
                        if let Some(hook) = slot.borrow_mut().as_mut() {
                            hook(id.as_str());
                        }
                    });
                    if dir_ready && write_blob_file(&dir, &id, &text) {
                        newly_written.push(id.clone());
                        written.insert(id);
                    }
                }
            }
        }
        let mut inner = self.inner.lock().expect("resident store lock");
        if inner.spilled_dir.as_deref() == Some(dir.as_str()) {
            inner.spilled.extend(newly_written);
        }
        let ResidentStoreInner {
            strings,
            bytes,
            utf8_bytes,
            evicted_count,
            evicted_bytes,
            ..
        } = &mut *inner;
        strings.retain(|id, text| {
            if !written.contains(id) {
                return true;
            }
            *bytes = bytes.saturating_sub(string_representation_bytes(text));
            *utf8_bytes = utf8_bytes.saturating_sub(text.len());
            *evicted_count += 1;
            *evicted_bytes += string_representation_bytes(text);
            false
        });
        true
    }

    /// Moves every string held by `other` into this store (oldest first, as if each were externalized
    /// here in that order), then applies this store's budget once. `other` is left empty.
    pub fn absorb(&self, other: &ResidentStringStore) {
        if Arc::ptr_eq(&self.inner, &other.inner) {
            return;
        }
        let drained: Vec<(String, Arc<String>)> = {
            let mut source = other.inner.lock().expect("resident store lock");
            source.bytes = 0;
            source.utf8_bytes = 0;
            source.strings.drain(..).collect()
        };
        let dir = self.resolved_blobs_dir();
        let mut inner = self.inner.lock().expect("resident store lock");
        if let Some(dir) = dir.as_deref() {
            validate_spilled(&mut inner, dir);
        }
        for (id, text) in drained {
            if let Some(index) = inner.strings.get_index_of(&id) {
                let last = inner.strings.len() - 1;
                inner.strings.move_index(index, last);
                continue;
            }
            // PERF-DIVERGENCE(senpi session-resident-store.ts): upstream makes the string resident
            // again and its next spill rewrites the blob; a string whose blob this store already
            // wrote to the current directory stays on disk, counted as evicted as that spill would.
            if dir.is_some() && inner.spilled.contains(&id) {
                inner.evicted_count += 1;
                inner.evicted_bytes += string_representation_bytes(&text);
                continue;
            }
            inner.bytes += string_representation_bytes(&text);
            inner.utf8_bytes += text.len();
            inner.strings.insert(id, text);
        }
        self.enforce_budget(&mut inner);
    }

    pub fn stats(&self) -> ResidentStoreStats {
        let inner = self.inner.lock().expect("resident store lock");
        ResidentStoreStats {
            blob_count: inner.strings.len(),
            blob_bytes: inner.bytes,
            evicted_count: inner.evicted_count,
            evicted_bytes: inner.evicted_bytes,
        }
    }

    /// Strings held in memory, their representation bytes and their UTF-8 length, kept as strings come and go.
    pub fn size(&self) -> ResidentStoreSize {
        let inner = self.inner.lock().expect("resident store lock");
        ResidentStoreSize {
            entries: inner.strings.len(),
            approx_bytes: inner.bytes,
            utf8_bytes: inner.utf8_bytes,
        }
    }

    pub fn resolved_blobs_dir(&self) -> Option<String> {
        self.blobs_dir.as_ref().and_then(|provider| provider())
    }

    pub fn externalize(&self, value: &Value) -> Value {
        if !contains_string(value, &|text| text.len() >= RESIDENT_STRING_MIN_BYTES) {
            return value.clone();
        }
        transform_json(value, &|text| Value::String(self.externalize_string(text)))
    }

    /// PERF-DIVERGENCE(senpi session-resident-store.ts): upstream externalizes by building a new object; this takes the value by move and rewrites large strings in place, avoiding a deep clone of every appended entry. The resulting value is identical.
    pub fn externalize_owned(&self, mut value: Value) -> Value {
        if contains_string(&value, &|text| text.len() >= RESIDENT_STRING_MIN_BYTES) {
            self.externalize_in_place(&mut value);
        }
        value
    }

    pub fn materialize(&self, value: &Value) -> Value {
        self.materialize_with(value, None)
    }

    /// PERF-DIVERGENCE(senpi session-resident-store.ts): upstream hands back the same object when nothing needs materializing; this borrows instead of deep-cloning in that case, so persisting an entry does not copy it. The value seen by callers is identical.
    pub fn materialize_cow<'a>(&self, value: &'a Value) -> Cow<'a, Value> {
        if !contains_resident_token(value) {
            return Cow::Borrowed(value);
        }
        Cow::Owned(self.materialize(value))
    }

    pub fn materialize_with(
        &self,
        value: &Value,
        on_missing: Option<MissingStringCallback<'_>>,
    ) -> Value {
        if !contains_resident_token(value) {
            return value.clone();
        }
        transform_json(value, &|text| match unpack_json(text) {
            Some(unpacked) => self.materialize_with(&unpacked, on_missing),
            None => Value::String(self.materialize_string(text, on_missing)),
        })
    }

    pub fn externalize_in_place(&self, value: &mut Value) {
        self.externalize_in_place_with_min(value, RESIDENT_STRING_MIN_BYTES);
    }

    pub fn externalize_in_place_with_min(&self, value: &mut Value, min_bytes: usize) {
        mutate_strings_in_place(value, &|text| {
            self.externalize_string_owned_in_place(text, min_bytes);
        });
    }

    pub fn materialize_in_place(&self, value: &mut Value) {
        let _ = self.materialize_in_place_missing(value);
    }

    /// Hydrates resident tokens reachable from `value` in place. Returns the ids whose string is neither in memory
    /// nor in the blob directory: their tokens stay in `value`, which must then not reach a consumer. Another process
    /// that opens the session removes the directory under a live one (senpi#1631).
    pub fn materialize_in_place_missing(&self, value: &mut Value) -> HashSet<String> {
        let missing = std::cell::RefCell::new(HashSet::new());
        mutate_strings_in_place(value, &|text| {
            if !text.starts_with(RESIDENT_STRING_PREFIX) {
                return;
            }
            let replacement = self.materialize_string(
                text,
                Some(&|id| {
                    missing.borrow_mut().insert(id.to_owned());
                    None
                }),
            );
            *text = replacement;
        });
        missing.into_inner()
    }

    /// `materialize_in_place` for strings that are back in memory: it reads no blob. Returns the ids still missing.
    pub fn hydrate_from_memory(&self, value: &mut Value) -> HashSet<String> {
        let missing = std::cell::RefCell::new(HashSet::new());
        mutate_strings_in_place(value, &|text| {
            let Some(id) = text.strip_prefix(RESIDENT_STRING_PREFIX) else {
                return;
            };
            let resident = self
                .inner
                .lock()
                .expect("resident store lock")
                .strings
                .get(id)
                .cloned();
            match resident {
                Some(resident) => *text = resident.as_ref().clone(),
                None => {
                    missing.borrow_mut().insert(id.to_owned());
                }
            }
        });
        missing.into_inner()
    }

    /// A copy of `value` with `replacement` in place of every resident token.
    pub fn replace_tokens(&self, value: &mut Value, replacement: &str) {
        mutate_strings_in_place(value, &|text| {
            if text.starts_with(RESIDENT_STRING_PREFIX) {
                *text = replacement.to_owned();
            }
        });
    }

    /// Holds every string of `value` that `wanted` names in memory again, and takes its id out of `wanted`.
    pub fn restore(&self, value: &Value, wanted: &mut HashSet<String>) {
        let mut pending = vec![value];
        while let Some(value) = pending.pop() {
            if wanted.is_empty() {
                return;
            }
            match value {
                Value::String(text) => {
                    if text.len() < RESTORABLE_STRING_MIN_LENGTH
                        || text.starts_with(RESIDENT_STRING_PREFIX)
                    {
                        continue;
                    }
                    let id = content_hash(text);
                    if wanted.remove(&id) {
                        self.restore_string(id, text);
                    }
                }
                Value::Array(items) => pending.extend(items.iter().rev()),
                Value::Object(object) => pending.extend(object.values().rev()),
                _ => {}
            }
        }
    }

    fn restore_string(&self, id: String, text: &str) {
        let mut inner = self.inner.lock().expect("resident store lock");
        if inner.strings.contains_key(&id) {
            return;
        }
        inner.bytes += string_representation_bytes(text);
        inner.utf8_bytes += text.len();
        inner.strings.insert(id, Arc::new(text.to_owned()));
    }

    fn externalize_string_owned_in_place(&self, text: &mut String, min_bytes: usize) {
        if text.len() < min_bytes || text.starts_with(RESIDENT_STRING_PREFIX) {
            return;
        }
        let id = content_hash(text);
        let token = format!("{RESIDENT_STRING_PREFIX}{id}");
        let owned = std::mem::replace(text, token);
        let mut inner = self.inner.lock().expect("resident store lock");
        if let Some(index) = inner.strings.get_index_of(&id) {
            let last = inner.strings.len() - 1;
            inner.strings.move_index(index, last);
            return;
        }
        inner.bytes += string_representation_bytes(&owned);
        inner.utf8_bytes += owned.len();
        inner.strings.insert(id, Arc::new(owned));
        self.enforce_budget(&mut inner);
    }

    pub fn externalize_string(&self, text: &str) -> String {
        if text.len() < RESIDENT_STRING_MIN_BYTES || text.starts_with(RESIDENT_STRING_PREFIX) {
            return text.to_owned();
        }
        let id = content_hash(text);
        let token = format!("{RESIDENT_STRING_PREFIX}{id}");
        let mut inner = self.inner.lock().expect("resident store lock");
        // PERF-DIVERGENCE(senpi session-resident-store.ts): upstream's Map delete+set is O(1); we move the hit to the most-recent slot in place instead of shift_remove + re-insert with a fresh String copy. Same LRU order, same stored text (the id is the content hash).
        if let Some(index) = inner.strings.get_index_of(&id) {
            let last = inner.strings.len() - 1;
            inner.strings.move_index(index, last);
            return token;
        }
        inner.strings.insert(id, Arc::new(text.to_owned()));
        inner.bytes += string_representation_bytes(text);
        inner.utf8_bytes += text.len();
        self.enforce_budget(&mut inner);
        token
    }

    pub fn materialize_string(
        &self,
        text: &str,
        on_missing: Option<MissingStringCallback<'_>>,
    ) -> String {
        let Some(id) = text.strip_prefix(RESIDENT_STRING_PREFIX) else {
            return text.to_owned();
        };
        {
            let mut inner = self.inner.lock().expect("resident store lock");
            // PERF-DIVERGENCE(senpi session-resident-store.ts): upstream's Map delete+set is O(1); we move the hit to the most-recent slot in place instead of shift_remove + re-insert with key/text copies. Same LRU order and returned text.
            if let Some(index) = inner.strings.get_index_of(id) {
                let last = inner.strings.len() - 1;
                inner.strings.move_index(index, last);
                if let Some((_, resident)) = inner.strings.get_index(last) {
                    return resident.as_ref().clone();
                }
            }
        }
        if let Some(hydrated) = self.read_blob(id) {
            return hydrated;
        }
        on_missing
            .and_then(|callback| callback(id))
            .unwrap_or_else(|| text.to_owned())
    }

    fn enforce_budget(&self, inner: &mut ResidentStoreInner) {
        while inner.bytes > self.max_bytes && !inner.strings.is_empty() {
            // PERF-DIVERGENCE(senpi session-resident-store.ts): upstream deletes the oldest Map key after writing it; we take ownership of the oldest entry and put it back at the front only if the write fails, instead of cloning its text first. Eviction order and byte accounting are identical.
            let Some((oldest_id, oldest)) = inner.strings.shift_remove_index(0) else {
                return;
            };
            if !self.write_blob(&oldest_id, &oldest, inner) {
                inner.strings.shift_insert(0, oldest_id, oldest);
                return;
            }
            inner.bytes = inner
                .bytes
                .saturating_sub(string_representation_bytes(&oldest));
            inner.utf8_bytes = inner.utf8_bytes.saturating_sub(oldest.len());
        }
    }

    fn write_blob(&self, id: &str, text: &str, inner: &mut ResidentStoreInner) -> bool {
        let Some(dir) = self.resolved_blobs_dir() else {
            return false;
        };
        // Recreating a removed directory must not leave the ids it held marked as written: the next spill would drop
        // their strings without writing them.
        if inner.spilled_dir.as_deref() == Some(dir.as_str()) {
            validate_spilled(inner, &dir);
        }
        if std::fs::create_dir_all(&dir).is_err() || !write_blob_file(&dir, id, text) {
            return false;
        }
        if inner.spilled_dir.as_deref() == Some(dir.as_str()) {
            inner.spilled.insert(id.to_owned());
        }
        inner.evicted_count += 1;
        inner.evicted_bytes += string_representation_bytes(text);
        true
    }

    fn read_blob(&self, id: &str) -> Option<String> {
        let dir = self.resolved_blobs_dir()?;
        let file = Path::new(&dir).join(format!("{id}.blob"));
        if let Ok(content) = std::fs::read_to_string(&file)
            && let Some(text) = blob_text(&content)
        {
            return Some(text);
        }
        let _ = std::fs::remove_file(&file);
        // The next spill of this id must write it again.
        self.inner
            .lock()
            .expect("resident store lock")
            .spilled
            .remove(id);
        None
    }
}

/// Starts tracking `dir` afresh unless the ids tracked are for `dir` and it still exists.
fn validate_spilled(inner: &mut ResidentStoreInner, dir: &str) {
    if inner.spilled_dir.as_deref() != Some(dir) || !Path::new(dir).is_dir() {
        inner.spilled.clear();
        inner.spilled_dir = Some(dir.to_owned());
    }
}

fn forget_spilled(inner: &mut ResidentStoreInner) {
    inner.spilled = HashSet::new();
    inner.spilled_dir = None;
    inner.epoch += 1;
}

/// Write one blob file into an existing `dir` unless it is already there.
fn write_blob_file(dir: &str, id: &str, text: &str) -> bool {
    let final_path = Path::new(dir).join(format!("{id}.blob"));
    if final_path.exists() {
        return true;
    }
    let sequence = BLOB_TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temp_path = Path::new(dir).join(format!("{id}.{sequence}.blob.tmp"));
    if !write_blob_envelope(&temp_path, text) || std::fs::rename(&temp_path, &final_path).is_err() {
        let _ = std::fs::remove_file(&temp_path);
        return false;
    }
    true
}

const BLOB_HEAD: &str = "{\"v\":1,\"text\":\"";
const BLOB_TAIL: &str = "\"}";

/// Text that JSON writes between quotes as it is: base64, which is what megabyte-sized blobs hold.
fn needs_no_escape(text: &str) -> bool {
    text.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'+' | b'/' | b'=' | b'-')
    })
}

/// The pieces of a blob's envelope, `JSON.stringify({ v: 1, text })`. A text that needs no escaping is written between
/// the envelope's two ends as it is: serializing it first copied every screenshot once more on its way to disk
/// (senpi#9702).
fn write_blob_envelope(path: &Path, text: &str) -> bool {
    use std::io::Write;
    let Ok(mut file) = std::fs::File::create(path) else {
        return false;
    };
    if needs_no_escape(text) {
        // One file handle writes the pieces: the session path takes no further blocking call (senpi#9713).
        return file.write_all(BLOB_HEAD.as_bytes()).is_ok()
            && file.write_all(text.as_bytes()).is_ok()
            && file.write_all(BLOB_TAIL.as_bytes()).is_ok();
    }
    let envelope = serde_json::json!({ "v": 1, "text": text });
    let Ok(serialized) = serde_json::to_string(&envelope) else {
        return false;
    };
    file.write_all(serialized.as_bytes()).is_ok()
}

/// The text of an envelope; `None` when it holds none. Fails on a file that is not an envelope (senpi#9702).
fn blob_text(content: &str) -> Option<String> {
    if let Some(inner) = content
        .strip_prefix(BLOB_HEAD)
        .and_then(|rest| rest.strip_suffix(BLOB_TAIL))
        && needs_no_escape(inner)
    {
        return Some(inner.to_owned());
    }
    let parsed: Value = serde_json::from_str(content).ok()?;
    parsed
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

#[cfg(test)]
thread_local! {
    /// How many strings `content_hash` hashed on this thread.
    static CONTENT_HASHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn content_hash(text: &str) -> String {
    #[cfg(test)]
    CONTENT_HASHES.with(|count| count.set(count.get() + 1));
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hex::encode(hasher.finalize())
}

// The walks below keep their pending nodes on the heap instead of the call stack, so deeply
// nested tool results cannot overflow it when a session goes idle or restores its messages
// (senpi#8747). Children are visited in key order, which keeps the token and LRU order.
// `contains_resident_token` (re-exported from `maho_ext_api`) walks the same way.

fn contains_string(value: &Value, predicate: &dyn Fn(&str) -> bool) -> bool {
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        match value {
            Value::String(text) if predicate(text) => return true,
            Value::Array(items) => pending.extend(items.iter().rev()),
            Value::Object(object) => pending.extend(object.values().rev()),
            _ => {}
        }
    }
    false
}

/// A container `transform_json` is rebuilding: the source children still to visit and the
/// transformed children so far. An object frame also holds the key of the child being built.
enum TransformFrame<'a> {
    Array(std::slice::Iter<'a, Value>, Vec<Value>),
    Object(serde_json::map::Iter<'a>, Map<String, Value>, String),
}

enum TransformStep<'a> {
    Leaf(Value),
    Open(TransformFrame<'a>),
}

impl<'a> TransformFrame<'a> {
    fn step(value: &'a Value, transform: &dyn Fn(&str) -> Value) -> TransformStep<'a> {
        TransformStep::Leaf(match value {
            Value::String(text) => transform(text),
            Value::Number(number) => {
                if number.as_f64().map(f64::is_finite).unwrap_or(false) {
                    value.clone()
                } else {
                    Value::Null
                }
            }
            Value::Null | Value::Bool(_) => value.clone(),
            Value::Array(items) => {
                return TransformStep::Open(Self::Array(
                    items.iter(),
                    Vec::with_capacity(items.len()),
                ));
            }
            Value::Object(object) => {
                return TransformStep::Open(Self::Object(object.iter(), Map::new(), String::new()));
            }
        })
    }

    fn next_child(&mut self) -> Option<&'a Value> {
        match self {
            Self::Array(items, _) => items.next(),
            Self::Object(entries, _, key) => entries.next().map(|(entry_key, item)| {
                key.clone_from(entry_key);
                item
            }),
        }
    }

    fn push(&mut self, child: Value) {
        match self {
            Self::Array(_, built) => built.push(child),
            Self::Object(_, built, key) => {
                built.insert(std::mem::take(key), child);
            }
        }
    }

    fn finish(self) -> Value {
        match self {
            Self::Array(_, built) => Value::Array(built),
            Self::Object(_, built, _) => Value::Object(built),
        }
    }
}

/// Replaces the object and array fields of a `message` entry's message, and a `custom` entry's
/// `data`, with one string of their JSON each. A parsed JSON tree costs several times its text (a
/// separate allocation for every key, string and map), which old entries pay without being read.
/// The packed string starts with `RESIDENT_STRING_PREFIX`, so readers treat it as any other
/// resident token; every `materialize` path restores the value, tokens inside it included.
///
/// Left whole: short scalar fields (`role`, `toolName`, ...), which resident readers compare; user
/// messages, whose content the session brief is read from; and ownership entries, which every write
/// is checked against.
pub(crate) fn pack_entry(entry: &mut Value) {
    match entry.get("type").and_then(Value::as_str) {
        Some("message") => {
            let Some(message) = entry.get_mut("message").and_then(Value::as_object_mut) else {
                return;
            };
            if message.get("role").and_then(Value::as_str) != Some("user") {
                message.values_mut().for_each(pack_json);
            }
        }
        Some("custom") => {
            let custom_type = entry.get("customType").and_then(Value::as_str);
            if crate::session_move::ownership::is_ownership_entry_type(custom_type) {
                return;
            }
            if let Some(data) = entry.get_mut("data") {
                pack_json(data);
            }
        }
        _ => {}
    }
}

/// Restores what `pack_entry` packed; other resident tokens stay.
pub(crate) fn unpack_entry(entry: &mut Value) {
    if let Some(message) = entry.get_mut("message").and_then(Value::as_object_mut) {
        message.values_mut().for_each(unpack_in_place);
    }
    if let Some(data) = entry.get_mut("data") {
        unpack_in_place(data);
    }
}

/// `entry` as it was before `pack_entry`, borrowed when nothing in it is packed.
pub(crate) fn unpacked_entry(entry: &Value) -> Cow<'_, Value> {
    let is_packed = |value: &Value| {
        value
            .as_str()
            .is_some_and(|text| packed_json(text).is_some())
    };
    let packed = entry.get("data").is_some_and(is_packed)
        || entry
            .get("message")
            .and_then(Value::as_object)
            .is_some_and(|message| message.values().any(is_packed));
    if !packed {
        return Cow::Borrowed(entry);
    }
    let mut entry = entry.clone();
    unpack_entry(&mut entry);
    Cow::Owned(entry)
}

/// `entry` with the packed message fields named in `fields` restored and every other packed value
/// left as its token; borrowed when none of them is packed.
pub(crate) fn with_unpacked_fields<'a>(entry: &'a Value, fields: &[&str]) -> Cow<'a, Value> {
    let mut entry = Cow::Borrowed(entry);
    for field in fields {
        let unpacked = entry
            .get("message")
            .and_then(|message| message.get(field))
            .and_then(Value::as_str)
            .and_then(unpack_json);
        if let Some(unpacked) = unpacked {
            entry.to_mut()["message"][*field] = unpacked;
        }
    }
    entry
}

fn pack_json(value: &mut Value) {
    let filled = match value {
        Value::Array(items) => !items.is_empty(),
        Value::Object(object) => !object.is_empty(),
        _ => false,
    };
    if filled {
        let mut packed = format!("{}{value}", *PACKED_JSON_PREFIX);
        packed.shrink_to_fit();
        *value = Value::String(packed);
    }
}

fn unpack_in_place(value: &mut Value) {
    if let Some(unpacked) = value.as_str().and_then(unpack_json) {
        *value = unpacked;
    }
}

fn packed_json(text: &str) -> Option<&str> {
    text.strip_prefix(PACKED_JSON_PREFIX.as_str())
}

fn unpack_json(text: &str) -> Option<Value> {
    let json = packed_json(text)?;
    // Cannot fail: only loaded entries are packed, so this parser already read the same value nested
    // deeper, inside its line.
    Some(serde_json::from_str(json).expect("a packed value is its own JSON"))
}

fn transform_json(value: &Value, transform: &dyn Fn(&str) -> Value) -> Value {
    let mut current = match TransformFrame::step(value, transform) {
        TransformStep::Leaf(leaf) => return leaf,
        TransformStep::Open(frame) => frame,
    };
    let mut ancestors = Vec::new();
    loop {
        if let Some(child) = current.next_child() {
            match TransformFrame::step(child, transform) {
                TransformStep::Leaf(leaf) => current.push(leaf),
                TransformStep::Open(frame) => {
                    ancestors.push(std::mem::replace(&mut current, frame))
                }
            }
            continue;
        }
        let finished = current.finish();
        let Some(parent) = ancestors.pop() else {
            return finished;
        };
        current = parent;
        current.push(finished);
    }
}

fn mutate_strings_in_place(value: &mut Value, transform: &dyn Fn(&mut String)) {
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        match value {
            Value::String(text) => transform(text),
            Value::Array(items) => pending.extend(items.iter_mut().rev()),
            // PERF-DIVERGENCE(senpi session-resident-store.ts): upstream rebuilds the object; we walk values_mut directly instead of cloning every key and re-looking it up. Key order and values are identical.
            Value::Object(object) => pending.extend(object.values_mut().rev()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KB: usize = 1024;

    #[test]
    fn absorb_moves_strings_in_order_and_applies_the_budget() {
        let staging = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        let first = staging.externalize_string(&"a".repeat(40 * KB));
        let second = staging.externalize_string(&"b".repeat(40 * KB));
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        store.absorb(&staging);
        assert_eq!(staging.stats().blob_count, 0);
        assert_eq!(staging.stats().blob_bytes, 0);
        assert_eq!(store.stats().blob_bytes, 80 * KB);
        assert_eq!(store.materialize_string(&first, None), "a".repeat(40 * KB));
        assert_eq!(store.materialize_string(&second, None), "b".repeat(40 * KB));
    }

    fn blob_files(dir: &str) -> Vec<String> {
        let mut files: Vec<String> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        files
    }

    #[test]
    fn externalizing_the_same_string_twice_counts_it_once() {
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        let text = "a".repeat(40 * KB);
        let first = store.externalize_string(&text);
        let after_first = store.size();
        assert_eq!(after_first.entries, 1);
        let second = store.externalize_string(&text);
        assert_eq!(second, first);
        assert_eq!(store.size(), after_first);
        assert_eq!(store.size().utf8_bytes, 40 * KB);
        assert_eq!(store.stats().blob_count, 1);
        assert_eq!(store.materialize_string(&second, None), text);
    }

    #[test]
    fn round_trips_large_strings_without_a_backing_directory() {
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        let text = "a".repeat(40 * KB);
        let token = store.externalize(&Value::from(text.clone()));
        assert_ne!(token, Value::from(text.clone()));
        assert_eq!(store.materialize(&token), Value::from(text));
    }

    #[test]
    fn never_evicts_without_a_recoverable_backing_directory() {
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(64 * KB),
            ..Default::default()
        });
        let first = store.externalize(&Value::from("x".repeat(40 * KB)));
        let second = store.externalize(&Value::from("y".repeat(40 * KB)));
        assert_eq!(store.materialize(&first), Value::from("x".repeat(40 * KB)));
        assert_eq!(store.materialize(&second), Value::from("y".repeat(40 * KB)));
        assert_eq!(store.stats().evicted_count, 0);
    }

    #[test]
    fn evicts_to_disk_over_budget_and_hydrates_transparently() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let blobs = tmp.path().join("blobs").to_string_lossy().into_owned();
        let dir = blobs.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(96 * KB),
            blobs_dir: Some(Arc::new(move || Some(dir.clone()))),
        });
        let texts: Vec<String> = ["a", "b", "c"].iter().map(|c| c.repeat(40 * KB)).collect();
        let tokens: Vec<Value> = texts
            .iter()
            .map(|text| store.externalize(&Value::from(text.clone())))
            .collect();
        let stats = store.stats();
        assert!(stats.evicted_count > 0);
        assert!(stats.blob_bytes <= 96 * KB);
        assert!(
            blob_files(&blobs)
                .iter()
                .any(|file| file.ends_with(".blob"))
        );
        for (index, token) in tokens.iter().enumerate() {
            assert_eq!(store.materialize(token), Value::from(texts[index].clone()));
        }
        assert!(store.stats().blob_bytes <= 96 * KB);
    }

    #[test]
    fn keeps_recently_used_strings_resident_and_evicts_the_oldest_first() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let provider_dir = dir.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(80 * KB),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        let old_text = "o".repeat(40 * KB);
        let old_token = store.externalize(&Value::from(old_text.clone()));
        store.externalize(&Value::from("n".repeat(40 * KB)));
        assert_eq!(store.materialize(&old_token), Value::from(old_text.clone()));
        store.externalize(&Value::from("t".repeat(40 * KB)));
        assert_eq!(store.materialize(&old_token), Value::from(old_text));
    }

    #[test]
    fn evict_hydrate_and_re_externalize_adds_no_blob_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let provider_dir = dir.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(KB),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        let text = "h".repeat(40 * KB);
        let token = store.externalize(&Value::from(text.clone()));
        let blob_files_after_eviction = blob_files(&dir).len();
        let evictions_after_first = store.stats().evicted_count;
        let hydrated = store.materialize(&token);
        let re_token = store.externalize(&hydrated);
        assert_eq!(re_token, token);
        assert_eq!(blob_files(&dir).len(), blob_files_after_eviction);
        assert_eq!(store.stats().evicted_count, evictions_after_first + 1);
    }

    #[test]
    fn stores_sharing_one_backing_directory_never_hydrate_each_others_text() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let dir_a = dir.clone();
        let dir_b = dir.clone();
        let store_a = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(KB),
            blobs_dir: Some(Arc::new(move || Some(dir_a.clone()))),
        });
        let store_b = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(KB),
            blobs_dir: Some(Arc::new(move || Some(dir_b.clone()))),
        });
        let text_a = "a".repeat(40 * KB);
        let text_b = "b".repeat(40 * KB);
        let token_a = store_a.externalize(&Value::from(text_a.clone()));
        let token_b = store_b.externalize(&Value::from(text_b.clone()));
        assert_eq!(store_a.materialize(&token_a), Value::from(text_a));
        assert_eq!(store_b.materialize(&token_b), Value::from(text_b));
    }

    #[test]
    fn keeps_strings_resident_when_the_backing_directory_is_unwritable() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, "not a directory").expect("write");
        let unwritable = blocker.join("blobs").to_string_lossy().into_owned();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(KB),
            blobs_dir: Some(Arc::new(move || Some(unwritable.clone()))),
        });
        let text = "k".repeat(40 * KB);
        let token = store.externalize(&Value::from(text.clone()));
        assert_eq!(store.materialize(&token), Value::from(text));
        assert_eq!(store.stats().blob_bytes, 40 * KB);
    }

    #[test]
    fn spills_resident_strings_to_the_backing_and_keeps_it_for_hydration() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let provider_dir = dir.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        let text = "s".repeat(40 * KB);
        let token = store.externalize(&Value::from(text.clone()));
        store.spill_resident();
        assert_eq!(store.stats().blob_count, 0);
        assert_eq!(store.stats().blob_bytes, 0);
        assert_eq!(store.materialize(&token), Value::from(text));
        assert_eq!(blob_files(&dir).len(), 1);
    }

    // senpi#9702: a text that needs no escaping is written between the envelope's two ends as it is, and read back
    // as the slice between them; the file is still the JSON envelope a reader of either shape accepts.
    #[test]
    fn a_blob_without_escapes_is_its_envelope_and_reads_back_without_parsing_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_path_buf();
        let provider_dir = dir.to_string_lossy().into_owned();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        let base64 = "QUJD".repeat(10 * KB);
        let token = store.externalize_string(&base64);
        store.spill_resident();
        let id = token.trim_start_matches(RESIDENT_STRING_PREFIX).to_owned();
        let blob = dir.join(format!("{id}.blob"));
        let content = std::fs::read_to_string(&blob).expect("blob");
        assert_eq!(content, format!("{BLOB_HEAD}{base64}{BLOB_TAIL}"));
        assert_eq!(
            serde_json::from_str::<Value>(&content).expect("the blob is JSON"),
            serde_json::json!({ "v": 1, "text": &base64 })
        );
        assert_eq!(store.materialize_string(&token, None), base64);

        let quoted = format!("say \"hi\" \\ {}\n", "x".repeat(40 * KB));
        let token = store.externalize_string(&quoted);
        store.spill_resident();
        let id = token.trim_start_matches(RESIDENT_STRING_PREFIX).to_owned();
        let content = std::fs::read_to_string(dir.join(format!("{id}.blob"))).expect("blob");
        assert_eq!(
            serde_json::from_str::<Value>(&content).expect("the blob is JSON"),
            serde_json::json!({ "v": 1, "text": &quoted })
        );
        assert_eq!(store.materialize_string(&token, None), quoted);
        assert_eq!(blob_text("garbage"), None);
        assert_eq!(blob_text("{}"), None);
    }

    #[test]
    fn hydrates_readable_but_corrupt_blobs_by_falling_back_to_the_caller() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let provider_dir = dir.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(KB),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        let text = "c".repeat(40 * KB);
        let token = store.externalize(&Value::from(text.clone()));
        let id = token
            .as_str()
            .unwrap_or_default()
            .trim_start_matches(RESIDENT_STRING_PREFIX)
            .to_owned();
        std::fs::write(std::path::Path::new(&dir).join(format!("{id}.blob")), "{}").expect("write");
        let recovered = store.materialize_with(&token, Some(&|_| Some(text.clone())));
        assert_eq!(recovered, Value::from(text));
    }

    #[test]
    fn re_externalizing_a_spilled_string_makes_it_resident_again_with_the_same_token() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let provider_dir = dir.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        let text = "r".repeat(40 * KB);
        let token = store.externalize(&Value::from(text.clone()));
        store.spill_resident();
        let hydrated = store.materialize(&token);
        assert_eq!(store.externalize(&hydrated), token);
        assert_eq!(store.stats().blob_count, 1);
    }

    #[test]
    fn eviction_after_blob_directory_removal_preserves_reexternalized_strings() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let provider_dir = dir.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(100 * KB),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        let texts: Vec<String> = ["p", "q"].iter().map(|c| c.repeat(40 * KB)).collect();
        let tokens: Vec<String> = texts
            .iter()
            .map(|text| store.externalize_string(text))
            .collect();
        store.spill_resident();
        for text in &texts {
            store.externalize_string(text);
        }

        std::fs::remove_dir_all(&dir).expect("remove blobs");
        let third = "r".repeat(40 * KB);
        let third_token = store.externalize_string(&third);
        store.spill_resident();

        for (token, text) in tokens.iter().zip(&texts) {
            assert_eq!(&store.materialize_string(token, Some(&|_| None)), text);
        }
        assert_eq!(store.materialize_string(&third_token, None), third);
    }

    #[test]
    fn a_corrupt_blob_is_removed_on_read_so_the_next_eviction_rewrites_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let provider_dir = dir.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(KB),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        let text = "z".repeat(40 * KB);
        let token = store.externalize(&Value::from(text.clone()));
        let id = token
            .as_str()
            .unwrap_or_default()
            .trim_start_matches(RESIDENT_STRING_PREFIX)
            .to_owned();
        let file = std::path::Path::new(&dir).join(format!("{id}.blob"));
        std::fs::write(&file, "garbage").expect("write");
        assert!(
            store
                .materialize_with(&token, Some(&|_| None))
                .as_str()
                .unwrap_or_default()
                .starts_with(RESIDENT_STRING_PREFIX)
        );
        assert!(!file.exists());
    }

    fn store_with_blobs(dir: &str) -> ResidentStringStore {
        let provider_dir = dir.to_owned();
        ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        })
    }

    /// Runs `action` and returns the ids of the blob files spills wrote meanwhile on this thread.
    fn spill_writes(action: impl FnOnce()) -> Vec<String> {
        let writes = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = std::rc::Rc::clone(&writes);
        BEFORE_SPILL_WRITE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |id: &str| {
                sink.borrow_mut().push(id.to_owned())
            }));
        });
        action();
        BEFORE_SPILL_WRITE.with(|slot| slot.borrow_mut().take());
        writes.take()
    }

    #[test]
    fn strings_already_on_disk_are_neither_rewritten_nor_made_resident_again() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let store = store_with_blobs(&dir);
        let text = "d".repeat(40 * KB);
        let token = store.externalize_string(&text);
        assert_eq!(spill_writes(|| store.spill_resident()).len(), 1);

        // A hydrated read re-externalized: resident again, already on disk.
        assert_eq!(store.externalize_string(&text), token);
        assert_eq!(store.stats().blob_count, 1);
        assert!(spill_writes(|| store.spill_resident()).is_empty());
        // The stats the rewrite-in-place spill produced: one more eviction of the same string.
        assert_eq!(
            store.stats(),
            ResidentStoreStats {
                blob_count: 0,
                blob_bytes: 0,
                evicted_count: 2,
                evicted_bytes: 2 * text.len(),
            }
        );

        // An idle release's tokenized copy absorbed: it stays on disk, counted as that spill would.
        let staging = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        assert_eq!(staging.externalize_string(&text), token);
        store.absorb(&staging);
        assert!(spill_writes(|| store.spill_resident()).is_empty());
        assert_eq!(
            store.stats(),
            ResidentStoreStats {
                blob_count: 0,
                blob_bytes: 0,
                evicted_count: 3,
                evicted_bytes: 3 * text.len(),
            }
        );
        assert_eq!(store.materialize_string(&token, None), text);
        assert_eq!(blob_files(&dir).len(), 1);
    }

    #[test]
    fn a_removed_blob_directory_or_a_corrupt_blob_is_written_again() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let store = store_with_blobs(&dir);
        let text = "g".repeat(40 * KB);
        let token = store.externalize_string(&text);
        store.spill_resident();

        std::fs::remove_dir_all(&dir).expect("remove blobs");
        let staging = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        staging.externalize_string(&text);
        store.absorb(&staging);
        assert_eq!(
            store.stats().blob_count,
            1,
            "absorbed again: its blob is gone"
        );
        assert_eq!(spill_writes(|| store.spill_resident()).len(), 1);
        assert_eq!(store.materialize_string(&token, None), text);

        let id = token.trim_start_matches(RESIDENT_STRING_PREFIX).to_owned();
        std::fs::write(Path::new(&dir).join(format!("{id}.blob")), "garbage").expect("write");
        assert_eq!(store.materialize_string(&token, Some(&|_| None)), token);
        store.externalize_string(&text);
        assert_eq!(spill_writes(|| store.spill_resident()), vec![id]);
        assert_eq!(store.materialize_string(&token, None), text);
    }

    #[test]
    fn a_spill_writes_outside_the_store_lock_and_keeps_each_string_readable_until_written() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let store = store_with_blobs(&dir);
        let first = "1".repeat(40 * KB);
        let second = "2".repeat(40 * KB);
        let tokens = [
            store.externalize_string(&first),
            store.externalize_string(&second),
        ];
        let reader = store.clone();
        let reads = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = std::rc::Rc::clone(&reads);
        let texts = [first.clone(), second.clone()];
        let expected = tokens.clone();
        BEFORE_SPILL_WRITE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |id: &str| {
                assert!(
                    reader.inner.try_lock().is_ok(),
                    "the store lock is free while writing"
                );
                let index = expected
                    .iter()
                    .position(|token| token.ends_with(id))
                    .expect("a spilled token");
                assert_eq!(
                    reader.materialize_string(&expected[index], None),
                    texts[index]
                );
                seen.set(seen.get() + 1);
            }));
        });
        store.spill_resident();
        BEFORE_SPILL_WRITE.with(|slot| slot.borrow_mut().take());
        assert_eq!(reads.get(), 2);
        assert_eq!(store.stats().blob_count, 0);
        assert_eq!(store.materialize_string(&tokens[0], None), first);
        assert_eq!(store.materialize_string(&tokens[1], None), second);
    }

    #[test]
    fn a_failed_spill_write_keeps_the_strings_resident_in_order() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, "not a directory").expect("write");
        let unwritable = blocker.join("blobs").to_string_lossy().into_owned();
        let store = store_with_blobs(&unwritable);
        let texts: Vec<String> = ["a", "b", "c"].iter().map(|c| c.repeat(40 * KB)).collect();
        let tokens: Vec<String> = texts.iter().map(|t| store.externalize_string(t)).collect();
        store.spill_resident();
        let inner = store.inner.lock().expect("resident store lock");
        let order: Vec<&str> = inner.strings.keys().map(String::as_str).collect();
        let expected: Vec<&str> = tokens
            .iter()
            .map(|token| token.trim_start_matches(RESIDENT_STRING_PREFIX))
            .collect();
        assert_eq!(order, expected);
        assert_eq!(inner.bytes, 3 * 40 * KB);
        assert_eq!(inner.evicted_count, 0);
    }

    #[test]
    fn a_ticket_taken_before_a_clear_or_a_blob_release_spills_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let store = store_with_blobs(&dir);
        let text = "t".repeat(40 * KB);
        let token = store.externalize_string(&text);
        let ticket = store.spill_ticket();
        store.release_blobs(None);
        assert!(!store.spill_resident_with_ticket(&ticket));
        assert_eq!(store.stats().blob_count, 1);
        assert!(blob_files(&dir).is_empty());

        let ticket = store.spill_ticket();
        assert!(store.spill_resident_with_ticket(&ticket));
        assert_eq!(store.stats().blob_count, 0);

        // Released with its directory: the ids written there are forgotten and written again.
        store.release_blobs(Some(dir.as_str()));
        assert!(!Path::new(&dir).exists());
        store.externalize_string(&text);
        assert_eq!(spill_writes(|| store.spill_resident()).len(), 1);
        assert_eq!(store.materialize_string(&token, None), text);

        let ticket = store.spill_ticket();
        store.externalize_string(&"u".repeat(40 * KB));
        store.clear();
        assert!(!store.spill_resident_with_ticket(&ticket));
        assert!(!Path::new(&dir).exists());
    }

    #[test]
    fn leaves_strings_resident_on_spill_without_a_backing_directory() {
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        let text = "p".repeat(40 * KB);
        let token = store.externalize(&Value::from(text.clone()));
        store.spill_resident();
        assert_eq!(store.materialize(&token), Value::from(text));
    }

    #[test]
    fn externalize_and_materialize_in_place_round_trip_runtime_state() {
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        let text = "m".repeat(40 * KB);
        let mut value = serde_json::json!({ "a": { "b": [text.clone()] }, "n": 1 });
        store.externalize_in_place(&mut value);
        assert!(
            value["a"]["b"][0]
                .as_str()
                .unwrap_or_default()
                .starts_with(RESIDENT_STRING_PREFIX)
        );
        store.materialize_in_place(&mut value);
        assert_eq!(value["a"]["b"][0], Value::from(text));
        assert_eq!(value["n"], 1);
    }

    #[test]
    fn removes_blob_files_on_clear() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let provider_dir = dir.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(KB),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        store.externalize(&Value::from("q".repeat(40 * KB)));
        assert!(!blob_files(&dir).is_empty());
        store.clear();
        assert!(!std::path::Path::new(&dir).exists());
        assert_eq!(store.stats(), ResidentStoreStats::default());
    }

    #[test]
    fn short_strings_and_already_resident_tokens_pass_through() {
        let store = ResidentStringStore::new(ResidentStringStoreOptions::default());
        assert_eq!(
            store.externalize(&Value::from("small")),
            Value::from("small")
        );
        let token = format!("{RESIDENT_STRING_PREFIX}deadbeef");
        assert_eq!(
            store.externalize(&Value::from(token.clone())),
            Value::from(token)
        );
    }

    #[test]
    fn round_trips_surrogate_pairs_through_eviction() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("blobs").to_string_lossy().into_owned();
        let provider_dir = dir.clone();
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(KB),
            blobs_dir: Some(Arc::new(move || Some(provider_dir.clone()))),
        });
        let text = "\u{1f600}".repeat(20 * KB);
        let token = store.externalize(&Value::from(text.clone()));
        assert_eq!(store.materialize(&token), Value::from(text));
    }

    #[test]
    fn transforms_nested_structures_and_preserves_non_strings() {
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        let text = "n".repeat(40 * KB);
        let value = serde_json::json!({ "list": [text.clone(), 1, true, null], "inner": { "s": text.clone() } });
        let externalized = store.externalize(&value);
        let round_tripped = store.materialize(&externalized);
        assert_eq!(round_tripped, value);
    }

    #[test]
    fn a_packed_entry_round_trips_with_its_order_unknown_fields_and_resident_strings() {
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        let original = serde_json::json!({
            "type": "message", "id": "e1", "parentId": "e0", "zeta": { "kept": true },
            "message": {
                "role": "toolResult", "toolCallId": "c1", "isError": false,
                "content": [{ "type": "text", "text": "r".repeat(40 * KB) }],
                "details": { "z": 0.1, "a": [1e300, -0.0, 18_446_744_073_709_551_615_u64, null, "\u{0}\u{1f600}\""] },
                "empty": []
            }
        });
        let mut packed = store.externalize(&original);
        let resident = packed.clone();
        pack_entry(&mut packed);
        assert!(packed["message"]["content"].is_string());
        assert!(packed["message"]["details"].is_string());
        assert_eq!(packed["message"]["toolCallId"], "c1");
        assert_eq!(packed["message"]["empty"], serde_json::json!([]));
        assert_eq!(packed["zeta"], original["zeta"]);
        assert!(contains_resident_token(&packed));

        // Parking and re-externalizing leave the packed text alone.
        assert_eq!(store.externalize(&packed), packed);
        let mut parked = packed.clone();
        store.externalize_in_place_with_min(&mut parked, 16);
        assert_eq!(parked["message"]["content"], packed["message"]["content"]);

        assert_eq!(unpacked_entry(&packed).to_string(), resident.to_string());
        assert_eq!(store.materialize(&packed).to_string(), original.to_string());
        unpack_entry(&mut packed);
        assert_eq!(packed.to_string(), resident.to_string());
        assert!(matches!(unpacked_entry(&packed), Cow::Borrowed(_)));
    }

    #[test]
    fn a_string_missing_inside_a_packed_value_is_reported_to_the_caller() {
        let store = ResidentStringStore::new(ResidentStringStoreOptions::default());
        let lost = format!("{RESIDENT_STRING_PREFIX}gone");
        let mut entry =
            serde_json::json!({ "type": "custom", "customType": "x", "data": { "text": lost } });
        pack_entry(&mut entry);
        let recovered =
            store.materialize_with(&entry, Some(&|id| Some(format!("from file: {id}"))));
        assert_eq!(recovered["data"]["text"], "from file: gone");
        assert_eq!(store.materialize(&entry)["data"]["text"], Value::from(lost));
    }

    #[test]
    fn user_messages_and_ownership_entries_are_not_packed() {
        for mut entry in [
            serde_json::json!({ "type": "message", "message": { "role": "user", "content": [{ "type": "text", "text": "hi" }] } }),
            serde_json::json!({ "type": "compaction", "details": { "a": 1 } }),
            serde_json::json!({ "type": "custom", "customType": crate::session_move::ownership::SESSION_MOVED, "data": { "a": 1 } }),
        ] {
            let before = entry.clone();
            pack_entry(&mut entry);
            assert_eq!(entry, before);
        }
    }

    const DEEP: usize = 65_536;

    /// Wraps `leaf` in `DEEP` arrays `[level, child]`, outermost level first.
    fn nest(leaf: Value) -> Value {
        // Direct `Value::Array` assembly, not `json!([level, child])`: the macro
        // routes a variable through `to_value`, whose serializer recurses per level,
        // so at `DEEP` levels building the fixture alone overflows the stack.
        (0..DEEP).fold(leaf, |child, level| {
            Value::Array(vec![Value::from(level), child])
        })
    }

    fn innermost(mut value: &Value) -> &Value {
        for level in (0..DEEP).rev() {
            assert_eq!(value.as_array().map(Vec::len), Some(2), "level {level}");
            assert_eq!(value[0], Value::from(level), "level {level}");
            value = &value[1];
        }
        value
    }

    /// `Value`'s own drop recurses per level, so deep test values are taken apart on the heap.
    fn dismantle(value: Value) {
        let mut pending = vec![value];
        while let Some(mut value) = pending.pop() {
            match &mut value {
                Value::Array(items) => pending.append(items),
                Value::Object(object) => {
                    pending.extend(std::mem::take(object).into_iter().map(|(_, item)| item));
                }
                _ => {}
            }
        }
    }

    /// Runs `work` on a stack far smaller than `DEEP` recursive frames would need.
    fn on_small_stack<'env, T: Send + 'env>(work: impl FnOnce() -> T + Send + 'env) -> T {
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(256 * KB)
                .spawn_scoped(scope, work)
                .expect("spawn small-stack walker")
                .join()
                .expect("walk finished without overflowing the stack")
        })
    }

    #[test]
    fn walks_deeply_nested_tool_details_without_overflowing_the_stack() {
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        let first = "a".repeat(40 * KB);
        let last = "b".repeat(40 * KB);
        let leaf =
            serde_json::json!({ "first": first, "shared": { "label": "unchanged" }, "last": last });
        let first_token = format!("{RESIDENT_STRING_PREFIX}{}", content_hash(&first));
        let last_token = format!("{RESIDENT_STRING_PREFIX}{}", content_hash(&last));
        let tokens = serde_json::json!({ "first": first_token, "shared": { "label": "unchanged" }, "last": last_token });
        let mut details = nest(leaf.clone());

        let (copy, restored, copy_has_tokens, restored_has_tokens) = on_small_stack(|| {
            let copy = store.externalize(&details);
            let restored = store.materialize(&copy);
            let copy_has_tokens = contains_resident_token(&copy);
            let restored_has_tokens = contains_resident_token(&restored);
            (copy, restored, copy_has_tokens, restored_has_tokens)
        });
        assert_eq!(innermost(&copy), &tokens);
        assert_eq!(innermost(&details), &leaf);
        assert_eq!(innermost(&restored), &leaf);
        assert!(copy_has_tokens);
        assert!(!restored_has_tokens);
        {
            let inner = store.inner.lock().expect("resident store lock");
            let ids: Vec<&str> = inner.strings.keys().map(String::as_str).collect();
            assert_eq!(ids, [content_hash(&first), content_hash(&last)]);
        }

        on_small_stack(|| store.externalize_in_place_with_min(&mut details, 1024));
        assert_eq!(innermost(&details), &tokens);
        on_small_stack(|| store.materialize_in_place(&mut details));
        assert_eq!(innermost(&details), &leaf);

        dismantle(copy);
        dismantle(restored);
        dismantle(details);
    }

    /// senpi#1631: a token whose string is gone stays in place and is reported; one whose string is back in
    /// memory, or found again in the session file, hydrates again without a blob read.
    #[test]
    fn reports_missing_tokens_and_restores_from_memory_or_the_file() {
        let store = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        let text = "m".repeat(2 * KB);
        let mut value = serde_json::json!({"content": [{"type": "text", "text": text}]});
        store.externalize_in_place_with_min(&mut value, 1024);
        let token = value["content"][0]["text"]
            .as_str()
            .expect("token")
            .to_owned();
        assert!(token.starts_with(RESIDENT_STRING_PREFIX));
        let id = token
            .strip_prefix(RESIDENT_STRING_PREFIX)
            .expect("id")
            .to_owned();

        let empty = ResidentStringStore::new(ResidentStringStoreOptions {
            max_bytes: Some(usize::MAX),
            ..Default::default()
        });
        let mut missing_value = value.clone();
        let missing = empty.materialize_in_place_missing(&mut missing_value);
        assert_eq!(missing, HashSet::from([id.clone()]));
        assert_eq!(
            missing_value["content"][0]["text"].as_str(),
            Some(token.as_str()),
            "a missing string leaves its token in the value"
        );

        let mut resident_value = value.clone();
        assert!(store.hydrate_from_memory(&mut resident_value).is_empty());
        assert_eq!(
            resident_value["content"][0]["text"].as_str(),
            Some(text.as_str())
        );

        let mut gone_value = value.clone();
        assert_eq!(
            empty.hydrate_from_memory(&mut gone_value),
            HashSet::from([id.clone()])
        );
        assert_eq!(
            gone_value["content"][0]["text"].as_str(),
            Some(token.as_str())
        );

        let mut wanted = HashSet::from([id.clone(), "never-seen".to_owned()]);
        empty.restore(
            &serde_json::json!({"nested": [{"text": text}]}),
            &mut wanted,
        );
        assert_eq!(wanted, HashSet::from(["never-seen".to_owned()]));
        let mut hydrated = serde_json::json!({"text": token});
        assert!(empty.hydrate_from_memory(&mut hydrated).is_empty());
        assert_eq!(hydrated["text"].as_str(), Some(text.as_str()));

        let mut replaced = serde_json::json!({"a": token, "b": "kept", "c": [token]});
        empty.replace_tokens(&mut replaced, "[lost]");
        assert_eq!(
            replaced,
            serde_json::json!({"a": "[lost]", "b": "kept", "c": ["[lost]"]})
        );
    }

    /// senpi#1631: a session file holds every picture of the conversation, so a restore hashes a string once and
    /// none after the last one it looked for.
    #[test]
    fn a_restore_hashes_the_string_it_finds_once_and_no_later_one() {
        let store = ResidentStringStore::default();
        let lost = "l".repeat(2 * KB);
        let id = content_hash(&lost);
        let mut wanted = HashSet::from([id.clone()]);
        let hashed = CONTENT_HASHES.with(std::cell::Cell::get);
        store.restore(&serde_json::json!([lost, "z".repeat(2 * KB)]), &mut wanted);
        assert_eq!(CONTENT_HASHES.with(std::cell::Cell::get) - hashed, 1);
        assert!(wanted.is_empty());
        let mut hydrated = serde_json::json!(format!("{RESIDENT_STRING_PREFIX}{id}"));
        assert!(store.hydrate_from_memory(&mut hydrated).is_empty());
        assert_eq!(hydrated.as_str(), Some(lost.as_str()));
    }
}
