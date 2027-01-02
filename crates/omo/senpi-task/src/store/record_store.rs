pub type RecordListenerCallback = std::sync::Arc<
    std::sync::Mutex<Option<std::sync::Arc<dyn Fn(&str, Option<&TaskRecord>) + Send + Sync>>>,
>;
pub type ListenerCallback = Option<std::sync::Arc<dyn Fn(&str, Option<&TaskRecord>) + Send + Sync>>;
use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::event_log::{append_task_event, event_log_path, redact_event_payload};
use super::private_directory::ensure_private_directory;
use super::record_lock::{
    is_windows_sharing_error, remove_if_present, retry_windows_sharing, with_task_record_lock,
    with_windows_retry,
};
use super::record_parse::parse_task_record;
use super::types::{
    ListTaskRecordsResult, PersistedTaskEvent, StateDirConfig, StoreError, TaskRecordDiagnostic,
    TombstoneResult, resolve_state_dir,
};
use crate::state::{
    ResidencyState, TaskId, TaskRecord, TaskStatus, TaskTransition, TaskTransitionResult,
    parse_task_id, transition_task_record,
};

const TOMBSTONE_SUFFIX: &str = ".json.expunging";
const SPAWN_FAILED_SUFFIX: &str = ".json.spawn-failed";
/// The debug-log message a committed transition's lost audit event is recorded under.
const LOST_AUDIT_EVENT_LOG: &str = "senpi-task transition audit event lost";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskRecordStoreResidentFigures {
    pub cached_records: usize,
    pub cached_record_bytes: usize,
    pub open_event_logs: usize,
}

/// Encode paused records additively so rollback readers retain a valid status.
pub fn to_storable_task_record(record: &TaskRecord) -> Result<Value, serde_json::Error> {
    let mut stored = serde_json::to_value(record)?;
    if let Some(fallback) = stored
        .get_mut("parent_model_fallback")
        .and_then(Value::as_object_mut)
    {
        fallback.remove("phase");
    }
    if record.status == TaskStatus::Paused {
        stored["status"] = Value::String("running".into());
        stored["paused"] = Value::Bool(true);
    }
    Ok(stored)
}

/// The post-commit observer every manager/lifecycle clone shares.
type MutationListener = std::sync::Arc<dyn Fn() + Send + Sync>;

/// Committed record and its status read under the same record lock, delivered after unlocking.
pub type WriteListener = std::sync::Arc<dyn Fn(&TaskRecord, Option<TaskStatus>) + Send + Sync>;

/// A parsed record plus the length and hash of the file text it was parsed from. Reuse is keyed
/// on content, not metadata: a same-length rewrite inside one mtime tick (or onto a reused inode)
/// must never serve a stale record, so only the JSON parse is skipped, never the read.
///
/// PERF-DIVERGENCE(senpi task-record-store.ts): upstream keeps no parse cache. The port's cache held
/// every full record, and `spawn_spec` (the child prompt) plus `final_response` are most of a record's
/// bytes, so the cached record drops both. No list predicate reads them; a record a caller keeps gets
/// them back from the file text that was just read to validate the entry, so callers see full records.
#[derive(Clone)]
struct CachedRecord {
    len: usize,
    hash: u64,
    record: TaskRecord,
    /// `record` had `spawn_spec` or `final_response` removed; a kept copy re-reads them from the text.
    slimmed: bool,
    warnings: Vec<String>,
}

impl CachedRecord {
    fn new(len: usize, hash: u64, record: &TaskRecord, warnings: Vec<String>) -> Self {
        let slimmed = record.spawn_spec.is_some() || record.final_response.is_some();
        let mut record = record.clone();
        record.spawn_spec = None;
        record.final_response = None;
        Self {
            len,
            hash,
            record,
            slimmed,
            warnings,
        }
    }

    fn matches(&self, text: &str) -> bool {
        self.len == text.len() && self.hash == text_hash(text)
    }

    /// The full record, given the exact file text this entry `matches`.
    fn full_record(&self, text: &str) -> Result<TaskRecord, StoreError> {
        let mut record = self.record.clone();
        if self.slimmed {
            let (spawn_spec, final_response) =
                super::record_parse::parse_heavy_fields(text).map_err(StoreError::Parse)?;
            record.spawn_spec = spawn_spec;
            record.final_response = final_response;
        }
        Ok(record)
    }
}

fn text_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

type ListCache = std::sync::Arc<std::sync::Mutex<std::collections::HashMap<PathBuf, CachedRecord>>>;

/// One parse cache per state directory for the whole process. Session replacement rebuilds the
/// task engine, and a per-store cache made every `/new` re-parse every retained record; entries
/// are validated against the file text on each read, so sharing never serves a stale record.
fn shared_list_cache(state_dir: &Path) -> ListCache {
    static CACHES: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, ListCache>>,
    > = std::sync::OnceLock::new();
    CACHES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(state_dir.to_path_buf())
        .or_default()
        .clone()
}

/// File-backed task record store rooted at the resolved state directory.
#[derive(Clone)]
pub struct TaskRecordStore {
    state_dir: PathBuf,
    record_listener: RecordListenerCallback,
    mutation_listener: std::sync::Arc<std::sync::Mutex<Option<MutationListener>>>,
    write_listener: std::sync::Arc<std::sync::Mutex<Option<WriteListener>>>,
    /// Per-task commit counters plus a store-wide wake generation, so a caller can park until ONE
    /// task changes or every waiter is woken at once. Entries are created by waiters, never by
    /// ordinary writes.
    task_changes: TaskChangeSignal,
    list_cache: ListCache,
    config_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

/// The commit versions of tasks with waiters plus store-wide wake/forget versions; one condvar
/// wakes every parked waiter and each predicate rechecks its own task or the store versions.
struct TaskChangeState {
    sequences: std::collections::HashMap<String, u64>,
    version: u64,
    wake_all_version: u64,
    last_forget_version: u64,
}

impl Default for TaskChangeState {
    fn default() -> Self {
        Self {
            sequences: std::collections::HashMap::new(),
            // A captured baseline is always >= 1, so a raw 0 passed to wait_task_change is
            // distinguishable from a token returned by task_change_seq.
            version: 1,
            wake_all_version: 0,
            last_forget_version: 0,
        }
    }
}

type TaskChangeSignal = std::sync::Arc<(std::sync::Mutex<TaskChangeState>, std::sync::Condvar)>;

impl std::fmt::Debug for TaskRecordStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskRecordStore")
            .field("state_dir", &self.state_dir)
            .finish_non_exhaustive()
    }
}

enum WriteMode {
    Create,
    Replace,
}

impl TaskRecordStore {
    pub fn new(config: &StateDirConfig) -> Self {
        let state_dir = resolve_state_dir(config);
        let store = Self {
            list_cache: shared_list_cache(&state_dir),
            state_dir,
            record_listener: Default::default(),
            mutation_listener: Default::default(),
            write_listener: Default::default(),
            task_changes: std::sync::Arc::new((
                std::sync::Mutex::new(TaskChangeState::default()),
                std::sync::Condvar::new(),
            )),
            config_generation: Default::default(),
        };
        let mut options = omo_config_core::default_load_options();
        options.cwd = Some(config.project_dir.to_string_lossy().into_owned());
        let resolved = omo_config_core::load_omo_config(&options);
        if let Err(error) = store.bind_config(&Value::Object(resolved.config)) {
            utils::logger::log(
                "senpi-task failed to record config generation mismatches",
                Some(&serde_json::json!({ "error": error.to_string() })),
            );
        }
        store
    }

    /// A content-addressed generation of the resolved omo config, shared by store clones.
    /// Zero is the initial generation before a host binds its configuration.
    pub fn config_generation(&self) -> u64 {
        self.config_generation
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn bind_config(&self, config: &Value) -> Result<(), StoreError> {
        use sha2::{Digest, Sha256};
        // Sort objects recursively: JSON key order is not a configuration change.
        fn canonical(value: &Value) -> Value {
            match value {
                Value::Object(entries) => Value::Object(
                    entries
                        .iter()
                        .map(|(key, value)| (key.clone(), canonical(value)))
                        .collect::<std::collections::BTreeMap<_, _>>()
                        .into_iter()
                        .collect(),
                ),
                Value::Array(values) => Value::Array(values.iter().map(canonical).collect()),
                other => other.clone(),
            }
        }
        let hash = Sha256::digest(canonical(config).to_string().as_bytes());
        // Keep the generation exactly representable by JSON/JavaScript numbers.
        let generation = hash[..6]
            .iter()
            .fold(0_u64, |acc, byte| (acc << 8) | u64::from(*byte))
            + 1;
        if self
            .config_generation
            .swap(generation, std::sync::atomic::Ordering::AcqRel)
            == generation
        {
            return Ok(());
        }
        for record in self.list()?.records {
            if let Some(stored) = record.config_generation
                && stored != generation
            {
                self.append_event(
                    &record.task_id,
                    &PersistedTaskEvent {
                        event_type:
                            crate::workpool::types::WorkpoolErrorCode::ConfigGenerationMismatch
                                .as_str()
                                .into(),
                        payload: serde_json::json!({
                            "stored_generation": stored,
                            "current_generation": generation,
                        }),
                    },
                )?;
            }
        }
        Ok(())
    }

    pub fn resident_figures(&self) -> TaskRecordStoreResidentFigures {
        let cache = self
            .list_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        TaskRecordStoreResidentFigures {
            cached_records: cache.len(),
            cached_record_bytes: cache.values().map(|entry| entry.len).sum(),
            // Event appends open and close their file within append_task_event; none stay resident.
            open_event_logs: 0,
        }
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// All manager/lifecycle clones share the post-commit observer. Clear it during shutdown.
    pub fn set_record_listener(&self, listener: ListenerCallback) {
        *self
            .record_listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = listener;
    }
    fn notify_record(&self, id: &str, record: Option<&TaskRecord>) {
        let listener = self
            .record_listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(listener) = listener {
            listener(id, record);
        }
    }
    pub fn set_mutation_listener(&self, listener: Option<MutationListener>) {
        *self
            .mutation_listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = listener;
    }

    /// Independent of the payload-free mutation observer; shared by all store clones.
    pub fn set_write_listener(&self, listener: Option<WriteListener>) {
        *self
            .write_listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = listener;
    }

    /// The task's current commit sequence. Capture this BEFORE reading the record: a commit that
    /// lands in between then makes [`Self::wait_task_change`] return at once instead of parking.
    pub fn task_change_seq(&self, task_id: &str) -> u64 {
        let mut state = self
            .task_changes
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = state.version;
        let baseline = state.wake_all_version;
        let version = state
            .sequences
            .entry(task_id.to_string())
            .or_insert(current);
        if *version < baseline {
            *version = baseline;
        }
        *version
    }

    /// Parks until `task_id` commits past `since`, every waiter is woken, the task is forgotten,
    /// or `timeout` elapses. Returns whether a change was observed. A task other than `task_id`
    /// commits without waking this waiter's predicate.
    pub fn wait_task_change(
        &self,
        task_id: &str,
        since: u64,
        timeout: std::time::Duration,
    ) -> bool {
        let (lock, condvar) = &*self.task_changes;
        let mut state = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A raw 0 has no captured baseline: start waiting from the store's current version so a
        // wake/forget that already happened does not wake a waiter that has not parked yet.
        let since = if since == 0 { state.version } else { since };
        if state.wake_all_version > since
            || (!state.sequences.contains_key(task_id) && state.last_forget_version > since)
        {
            return true;
        }
        state.sequences.entry(task_id.to_string()).or_insert(since);
        let changed = |state: &TaskChangeState| {
            state.wake_all_version > since
                || match state.sequences.get(task_id) {
                    Some(&version) => version > since,
                    None => true,
                }
        };
        let (state, _) = condvar
            .wait_timeout_while(state, timeout, |state| !changed(state))
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        changed(&state)
    }

    /// Wakes every parked `wait_task_change` waiter, e.g. a retry pause a manager shutdown ends.
    pub(crate) fn wake_all_task_changes(&self) {
        let (lock, condvar) = &*self.task_changes;
        let mut state = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.version = state.version.saturating_add(1);
        state.wake_all_version = state.version;
        condvar.notify_all();
    }

    fn notify_task_change(&self, task_id: &str, advance_version: bool) {
        // Only tasks with a parked waiter own a sequence; an ordinary write must not grow the map,
        // but a committed write advances the store version so a baseline captured afterwards is
        // never older than an event that already happened.
        let (lock, condvar) = &*self.task_changes;
        let mut state = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let waiting = state.sequences.contains_key(task_id);
        if !waiting && !advance_version {
            return;
        }
        state.version = state.version.saturating_add(1);
        if waiting {
            let version = state.version;
            state.sequences.insert(task_id.to_string(), version);
            condvar.notify_all();
        }
    }

    fn notify_write(&self, record: &TaskRecord, previous_status: Option<TaskStatus>) {
        self.notify_task_change(&record.task_id, previous_status.is_some());
        let listener = self
            .write_listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(listener) = listener
            && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                listener(record, previous_status)
            }))
            .is_err()
        {
            eprintln!("task write observer panicked after commit");
        }
    }

    fn notify_mutation(&self) {
        let listener = self
            .mutation_listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(listener) = listener {
            listener();
        }
    }

    fn tasks_dir(&self) -> PathBuf {
        self.state_dir.join("tasks")
    }

    fn task_path(&self, task_id: TaskId) -> PathBuf {
        self.tasks_dir().join(format!("{task_id}.json"))
    }

    fn tombstone_path(&self, task_id: TaskId) -> PathBuf {
        self.tasks_dir()
            .join(format!("{task_id}{TOMBSTONE_SUFFIX}"))
    }

    /// The sidecar a failed spawn publishes its terminal record at (omo#11269): the held
    /// Windows target is never replaced or deleted, so readers resolve this path instead.
    fn spawn_failure_path(&self, task_id: TaskId) -> PathBuf {
        self.tasks_dir()
            .join(format!("{task_id}.json.spawn-failed"))
    }

    /// The path every reader and replacement resolves for `path` ([`resolve_record_path`]).
    fn record_write_path(&self, path: &Path) -> PathBuf {
        resolve_record_path(path)
    }

    /// One directory listing: the record files (sorted) and the spawn-failure sidecars present,
    /// so a listing resolves each record's sidecar from the same read instead of a stat per record.
    fn record_files(&self) -> Result<(Vec<PathBuf>, HashSet<PathBuf>), StoreError> {
        let tasks_dir = self.tasks_dir();
        ensure_private_directory(&tasks_dir)?;
        let mut files = Vec::new();
        let mut sidecars = HashSet::new();
        for entry in std::fs::read_dir(&tasks_dir)?.filter_map(Result::ok) {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                files.push(path);
            } else if path.to_string_lossy().ends_with(SPAWN_FAILED_SUFFIX) {
                sidecars.insert(path);
            }
        }
        files.sort();
        Ok((files, sidecars))
    }

    /// Creates a new record file; an existing file for the id is a [`StoreError::Collision`].
    pub fn save(&self, record: &TaskRecord) -> Result<(), StoreError> {
        let task_id = parse_task_id(&record.task_id)?;
        let sidecar = self.spawn_failure_path(task_id);
        if sidecar.exists() {
            // The sidecar belongs to a record only while that record (or its tombstone, while it
            // is being expunged) exists - the same rule every reader uses. A tombstone means the
            // id is mid-expunge, so it is taken. With neither, the sidecar is an orphan of an
            // interrupted removal: it can never be read, so it is cleared instead of blocking
            // the id (a new record beside it would otherwise be shadowed by it).
            if self.task_path(task_id).exists() || self.tombstone_path(task_id).exists() {
                return Err(StoreError::Collision {
                    task_id,
                    path: self.task_path(task_id),
                });
            }
            remove_if_present(&sidecar)?;
        }
        // As in pinned record-store.ts, exclusive record creation is the claim arbiter.
        // A lock adds a delete-pending race without strengthening CREATE_NEW uniqueness.
        self.write_record(record, WriteMode::Create)?;
        self.notify_write(record, None);
        self.notify_record(&record.task_id, Some(record));
        self.notify_mutation();
        Ok(())
    }

    /// Manager-owned overwrite for bookkeeping outside the transition table.
    pub fn replace(&self, record: &TaskRecord) -> Result<(), StoreError> {
        let path = self.task_path(parse_task_id(&record.task_id)?);
        let previous_status = with_task_record_lock(&path, || {
            // An unreadable old record must not prevent a manager-owned replacement.
            let previous = read_record(&path, &mut Vec::new())
                .ok()
                .flatten()
                .map(|old| old.status);
            let target = self.record_write_path(&path);
            self.write_record_at(&target, record, WriteMode::Replace)?;
            Ok(previous)
        })?;
        self.notify_write(record, previous_status);
        self.notify_record(&record.task_id, Some(record));
        self.notify_mutation();
        Ok(())
    }

    /// Commits a terminal spawn-failure marker at the sidecar path without replacing or deleting
    /// the (possibly Windows-held) target (omo#11269). Guards mirror upstream: same owner/epoch,
    /// still pending or running, and no child session/pid yet. Returns the fresh record unchanged
    /// when a guard refuses, `None` when the record is gone.
    ///
    /// `timestamp` comes from the caller's clock, like every other transition. Observers are told
    /// only when the marker was actually written, with the status it replaced, so a refused call
    /// on an already-terminal record never repeats the terminal notice.
    pub fn mark_spawn_failed(
        &self,
        record: &TaskRecord,
        error_message: Option<&str>,
        timestamp: &str,
    ) -> Result<Option<TaskRecord>, StoreError> {
        let task_id = parse_task_id(&record.task_id)?;
        let path = self.task_path(task_id);
        let outcome = with_task_record_lock(&path, || {
            let Some(fresh) = read_record(&path, &mut Vec::new())? else {
                return Ok(None);
            };
            if fresh.host_pid != record.host_pid
                || fresh.notification.run_epoch != record.notification.run_epoch
            {
                return Ok(Some((fresh, None)));
            }
            if !matches!(fresh.status, TaskStatus::Pending | TaskStatus::Running) {
                return Ok(Some((fresh, None)));
            }
            if fresh.child_session_id.is_some()
                || fresh.host_session.is_some()
                || fresh.pid.is_some()
            {
                return Ok(Some((fresh, None)));
            }
            let timestamp = timestamp.to_string();
            let failed = TaskRecord {
                status: TaskStatus::Error,
                residency_state: ResidencyState::Disposed,
                error_message: Some(
                    error_message
                        .unwrap_or("spawn bookkeeping failed")
                        .to_string(),
                ),
                terminal_at: Some(timestamp.clone()),
                updated_at: timestamp,
                ..fresh.clone()
            };
            let sidecar = self.spawn_failure_path(task_id);
            let payload = serde_json::to_string(
                &to_storable_task_record(&failed)
                    .map_err(|error| StoreError::Parse(error.to_string()))?,
            )
            .map_err(|error| StoreError::Parse(error.to_string()))?;
            write_atomic_at(&sidecar, &payload)?;
            // The cache is keyed by the resolved path; drop the stale primary entry so the
            // next read resolves the sidecar.
            self.list_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&path);
            Ok(Some((failed, Some(fresh.status))))
        })?;
        let Some((record, replaced)) = outcome else {
            return Ok(None);
        };
        if let Some(previous_status) = replaced {
            self.notify_write(&record, Some(previous_status));
            self.notify_record(&record.task_id, Some(&record));
            self.notify_mutation();
        }
        Ok(Some(record))
    }

    /// Serialized read-modify-write over the freshest on-disk record; returning an equal record
    /// skips the write.
    pub fn mutate(
        &self,
        task_id: &str,
        mutation: impl FnOnce(&TaskRecord) -> TaskRecord,
    ) -> Result<Option<TaskRecord>, StoreError> {
        let path = self.task_path(parse_task_id(task_id)?);
        let (result, previous_status, written) = with_task_record_lock(&path, || {
            let Some(current) = read_record(&path, &mut Vec::new())? else {
                return Ok((None, None, false));
            };
            let next = mutation(&current);
            let written = next != current;
            if written {
                let target = self.record_write_path(&path);
                self.write_record_at(&target, &next, WriteMode::Replace)?;
            }
            Ok((Some(next), Some(current.status), written))
        })?;
        if written && let Some(record) = &result {
            self.notify_write(record, previous_status);
        }
        self.notify_record(task_id, result.as_ref());
        self.notify_mutation();
        Ok(result)
    }

    pub fn load(&self, task_id: &str) -> Result<Option<TaskRecord>, StoreError> {
        let path = self.task_path(parse_task_id(task_id)?);
        let path = self.record_write_path(&path);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.list_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&path);
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        self.parse_and_cache(&path, text, &mut Vec::new())
    }

    pub fn list(&self) -> Result<ListTaskRecordsResult, StoreError> {
        self.list_matching(|_| true)
    }

    /// [`Self::list`] that keeps (and therefore clones) only the records `keep` accepts;
    /// diagnostics are reported for every file exactly as `list` does.
    // PERF-DIVERGENCE(senpi task-record-store.ts): upstream lists and clones every task record and lets callers filter afterwards; this port filters on the cached record by reference and clones only the matches to avoid an O(N) clone per admission pass. The kept records and diagnostics are identical to filtering the `list` result.
    pub fn list_matching(
        &self,
        mut keep: impl FnMut(&TaskRecord) -> bool,
    ) -> Result<ListTaskRecordsResult, StoreError> {
        let (files, sidecars) = self.record_files()?;
        self.list_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|path, _| files.binary_search(path).is_ok() || sidecars.contains(path));
        let mut records = Vec::new();
        let mut diagnostics = Vec::new();
        let mut any_live = false;
        for file_path in files {
            let path = resolved_in(&file_path, &sidecars);
            let text = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            {
                let cache = self
                    .list_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(cached) = cache.get(&path).filter(|cached| cached.matches(&text)) {
                    any_live |= matches!(
                        cached.record.status,
                        TaskStatus::Pending | TaskStatus::Running | TaskStatus::Paused
                    );
                    if keep(&cached.record) {
                        records.push(cached.full_record(&text)?);
                    }
                    diagnostics.extend(cached.warnings.iter().map(|message| {
                        TaskRecordDiagnostic::ParseWarning {
                            path: path.clone(),
                            message: message.clone(),
                        }
                    }));
                    continue;
                }
            }
            let mut warnings = Vec::new();
            match self.parse_and_cache(&path, text, &mut warnings) {
                Ok(Some(record)) => {
                    any_live |= matches!(
                        record.status,
                        TaskStatus::Pending | TaskStatus::Running | TaskStatus::Paused
                    );
                    if keep(&record) {
                        records.push(record);
                    }
                    diagnostics.extend(warnings.into_iter().map(|message| {
                        TaskRecordDiagnostic::ParseWarning {
                            path: path.clone(),
                            message,
                        }
                    }));
                }
                Ok(None) => {}
                Err(StoreError::Parse(message)) => {
                    diagnostics.push(TaskRecordDiagnostic::ParseError { path, message });
                }
                Err(error) => return Err(error),
            }
        }
        if !any_live {
            let mut cache = self
                .list_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.clear();
            cache.shrink_to_fit();
        }
        Ok(ListTaskRecordsResult {
            records,
            diagnostics,
        })
    }

    /// First record, in [`Self::list`] order, matching `pred`; stops scanning at the match.
    /// Parse errors are skipped as in `list`. Shares the list cache, which is revalidated by
    /// file stamp on every read, so cross-process owner claims are always seen.
    pub fn find_record(
        &self,
        mut pred: impl FnMut(&TaskRecord) -> bool,
    ) -> Result<Option<TaskRecord>, StoreError> {
        let (files, sidecars) = self.record_files()?;
        for file_path in files {
            let path = resolved_in(&file_path, &sidecars);
            let text = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            {
                let cache = self
                    .list_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(cached) = cache.get(&path).filter(|cached| cached.matches(&text)) {
                    if pred(&cached.record) {
                        return Ok(Some(cached.full_record(&text)?));
                    }
                    continue;
                }
            }
            match self.parse_and_cache(&path, text, &mut Vec::new()) {
                Ok(Some(record)) if pred(&record) => return Ok(Some(record)),
                Ok(_) | Err(StoreError::Parse(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    /// Parses already-read `text` for `path` outside the cache lock and caches the parse keyed by
    /// that exact text; a failed parse drops any entry for the path.
    fn parse_and_cache(
        &self,
        path: &Path,
        text: String,
        warnings: &mut Vec<String>,
    ) -> Result<Option<TaskRecord>, StoreError> {
        let parsed = parse_record_text(path, &text, warnings);
        let (len, hash) = (text.len(), text_hash(&text));
        drop(text);
        let mut cache = self
            .list_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &parsed {
            Ok(Some(record)) => {
                cache.insert(
                    path.to_path_buf(),
                    CachedRecord::new(len, hash, record, warnings.clone()),
                );
            }
            _ => {
                cache.remove(path);
            }
        }
        parsed
    }

    pub fn append_event(
        &self,
        task_id: &str,
        event: &PersistedTaskEvent,
    ) -> Result<PathBuf, StoreError> {
        append_task_event(&self.state_dir, parse_task_id(task_id)?, event)
    }

    pub fn transition(
        &self,
        task_id: &str,
        transition: &TaskTransition,
    ) -> Result<TaskTransitionResult, StoreError> {
        self.transition_expected_epoch(task_id, transition, None)
            .and_then(|result| {
                result.ok_or_else(|| {
                    StoreError::Parse("unfenced transition was unexpectedly stale".to_string())
                })
            })
    }

    pub fn transition_expected_epoch(
        &self,
        task_id: &str,
        transition: &TaskTransition,
        expected_run_epoch: Option<i64>,
    ) -> Result<Option<TaskTransitionResult>, StoreError> {
        let parsed = parse_task_id(task_id)?;
        let path = self.task_path(parsed);
        let (result, previous_status) = with_task_record_lock(&path, || {
            let record = read_record(&path, &mut Vec::new())?
                .ok_or_else(|| StoreError::NotFound(task_id.to_string()))?;
            if expected_run_epoch.is_some_and(|expected| record.notification.run_epoch != expected)
            {
                return Ok((None, Some(record.status)));
            }
            let result = transition_task_record(&record, transition);
            let payload = serde_json::to_value(&result.audit).unwrap_or(Value::Null);
            // The record is written before its audit event (omo 33d3e94b3d): a refused record
            // write must not leave an event claiming a transition that never happened.
            if result.applied {
                let target = self.record_write_path(&path);
                self.write_record_at(&target, &result.record, WriteMode::Replace)?;
            }
            let event = PersistedTaskEvent {
                event_type: result.audit.type_name().to_string(),
                payload,
            };
            if let Err(error) = append_task_event(&self.state_dir, parsed, &event) {
                if !result.applied {
                    return Err(error);
                }
                // The transition is already committed. Reporting failure would make a retry see
                // `applied = false` and drop the audit event silently, so keep the commit and
                // record the lost event in the debug log instead.
                utils::logger::log(
                    LOST_AUDIT_EVENT_LOG,
                    Some(&lost_audit_event_log(task_id, &event, &error)),
                );
            }
            Ok((Some(result), Some(record.status)))
        })?;
        if let Some(result) = &result
            && result.applied
        {
            self.notify_write(&result.record, previous_status);
        }
        if let Some(result) = &result {
            self.notify_record(task_id, Some(&result.record));
            self.notify_mutation();
        }
        Ok(result)
    }

    /// Deletes every durable artifact of a task, record last; idempotent.
    pub fn remove(&self, task_id: &str) -> Result<(), StoreError> {
        let parsed = parse_task_id(task_id)?;
        let path = self.task_path(parsed);
        with_task_record_lock(&path, || self.remove_record(parsed))?;
        self.forget_task_change(task_id);
        self.notify_record(task_id, None);
        self.notify_mutation();
        Ok(())
    }

    /// TTL expunge phase 1: under the lock, re-read and tombstone unless `should_retain` holds.
    pub fn tombstone_if_expired(
        &self,
        task_id: &str,
        should_retain: impl FnOnce(&TaskRecord) -> bool,
    ) -> Result<TombstoneResult, StoreError> {
        let parsed = parse_task_id(task_id)?;
        let path = self.task_path(parsed);
        ensure_private_directory(&self.tasks_dir())?;
        let result = with_task_record_lock(&path, || {
            let Some(current) = read_record(&path, &mut Vec::new())? else {
                return Ok(TombstoneResult::Missing);
            };
            if should_retain(&current) {
                return Ok(TombstoneResult::Retained);
            }
            std::fs::rename(&path, self.tombstone_path(parsed))?;
            Ok(TombstoneResult::Tombstoned(Box::new(current)))
        })?;
        if matches!(result, TombstoneResult::Tombstoned(_)) {
            self.notify_record(task_id, None);
            self.notify_mutation();
        }
        Ok(result)
    }

    /// The tombstoned record an interrupted expunge left behind (upstream `loadTombstone`);
    /// `None` when the tombstone is absent.
    pub fn load_tombstone(&self, task_id: &str) -> Result<Option<TaskRecord>, StoreError> {
        let parsed = parse_task_id(task_id)?;
        let path = self.tombstone_path(parsed);
        read_record(&path, &mut Vec::new())
    }

    /// TTL expunge phase 2 and crash recovery; the record is already committed to deletion.
    pub fn complete_expunge(&self, task_id: &str) -> Result<(), StoreError> {
        let parsed = parse_task_id(task_id)?;
        self.remove_record(parsed)?;
        remove_if_present(&self.tombstone_path(parsed))?;
        self.forget_task_change(task_id);
        self.notify_record(task_id, None);
        self.notify_mutation();
        Ok(())
    }

    /// A removed task can never commit again, and its id is never reused, so a parked waiter would
    /// only time out. Drop the signal instead of keeping one entry per task for the daemon's lifetime.
    fn forget_task_change(&self, task_id: &str) {
        let (lock, condvar) = &*self.task_changes;
        let mut state = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.sequences.remove(task_id).is_some() {
            state.version = state.version.saturating_add(1);
            state.last_forget_version = state.version;
            condvar.notify_all();
        }
    }

    /// Whether a sequence entry exists for `task_id`. Test-only: the map is an implementation detail.
    #[cfg(test)]
    pub(crate) fn waits_on(&self, task_id: &str) -> bool {
        self.task_changes
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sequences
            .contains_key(task_id)
    }

    pub fn restore_expunging(&self, task_id: &str) -> Result<(), StoreError> {
        let parsed = parse_task_id(task_id)?;
        let path = self.task_path(parsed);
        with_task_record_lock(&path, || {
            std::fs::rename(self.tombstone_path(parsed), &path)?;
            Ok(())
        })?;
        let record = self.load(task_id)?;
        self.notify_record(task_id, record.as_ref());
        self.notify_mutation();
        Ok(())
    }
    pub fn list_expunging(&self) -> Result<Vec<String>, StoreError> {
        let tasks_dir = self.tasks_dir();
        ensure_private_directory(&tasks_dir)?;
        let mut ids: Vec<String> = std::fs::read_dir(&tasks_dir)?
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter_map(|name| name.strip_suffix(TOMBSTONE_SUFFIX).map(str::to_string))
            .filter(|name| parse_task_id(name).is_ok())
            .collect();
        ids.sort();
        Ok(ids)
    }

    fn remove_record(&self, task_id: TaskId) -> Result<(), StoreError> {
        let children = self.state_dir.join("children").join(task_id.to_string());
        match std::fs::remove_dir_all(&children) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        remove_if_present(
            &self
                .state_dir
                .join("completion-results")
                .join(format!("{task_id}.txt")),
        )?;
        remove_if_present(&event_log_path(&self.state_dir, task_id))?;
        remove_if_present(&self.task_path(task_id))?;
        remove_if_present(&self.spawn_failure_path(task_id))?;
        self.list_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.task_path(task_id));
        Ok(())
    }

    fn write_record(&self, record: &TaskRecord, mode: WriteMode) -> Result<(), StoreError> {
        let task_id = parse_task_id(&record.task_id)?;
        let path = self.task_path(task_id);
        self.write_record_at(&path, record, mode)
    }

    fn write_record_at(
        &self,
        path: &Path,
        record: &TaskRecord,
        mode: WriteMode,
    ) -> Result<(), StoreError> {
        let task_id = parse_task_id(&record.task_id)?;
        ensure_private_directory(&self.tasks_dir())?;
        let stamped = crate::lifecycle::owner_process::with_host_claim(record, || {
            crate::shared::iso_from_ms(
                i64::try_from(crate::state::system_now_ms()).unwrap_or(i64::MAX),
            )
        });
        let record = stamped.as_ref().unwrap_or(record);
        let payload = if record.status == TaskStatus::Paused {
            serde_json::to_string(
                &to_storable_task_record(record)
                    .map_err(|error| StoreError::Parse(error.to_string()))?,
            )
        } else {
            serde_json::to_string(record)
        }
        .map_err(|error| StoreError::Parse(error.to_string()))?;
        let cached = CachedRecord::new(payload.len(), text_hash(&payload), record, Vec::new());
        match mode {
            WriteMode::Create => {
                let mut file = match retry_windows_sharing(|| {
                    OpenOptions::new().write(true).create_new(true).open(path)
                }) {
                    Ok(file) => file,
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                        return Err(StoreError::Collision {
                            task_id,
                            path: path.to_path_buf(),
                        });
                    }
                    Err(error) => return Err(error.into()),
                };
                file.write_all(payload.as_bytes())?;
            }
            WriteMode::Replace => {
                write_atomic_at(path, &payload)?;
            }
        }
        self.list_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(path.to_path_buf(), cached);
        Ok(())
    }
}

/// The atomic writer shared by record replacement and the spawn-failure sidecar: write a
/// pid+random temp sibling, rename with bounded Windows-sharing retries (1,270 ms total),
/// and clean the temp without ever masking the write's cause (844cc01d4c). An exhausted
/// Windows hold surfaces as [`StoreError::RecordWrite`]; other errors keep their IO form.
fn write_atomic_at(path: &Path, payload: &str) -> Result<(), StoreError> {
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let tmp = PathBuf::from(tmp);
    let write: Result<(), StoreError> = std::fs::write(&tmp, payload)
        .map_err(StoreError::Io)
        .and_then(|()| {
            with_windows_retry(&mut || std::fs::rename(&tmp, path)).map_err(|error| {
                if is_windows_sharing_error(&error) {
                    StoreError::RecordWrite(describe_io_error(&error, Some(path)))
                } else {
                    StoreError::Io(error)
                }
            })
        });
    // One cleanup attempt, not a retried one: after a successful rename the temp is already gone
    // (NotFound), and after an exhausted hold a second 1,270 ms of retries would keep the record
    // lock held for no reader's benefit. Cleanup must never replace the write's cause; a
    // leftover temp is ignored by every reader (listings take `.json` files only).
    if let Err(error) = std::fs::remove_file(&tmp)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        utils::logger::log(
            "senpi-task temporary record cleanup failed",
            Some(&serde_json::json!({
                "file": tmp.file_name().map(|name| name.to_string_lossy().into_owned()),
                "error": describe_io_error(&error, Some(&tmp)),
            })),
        );
    }
    write
}

fn describe_io_error(error: &std::io::Error, path: Option<&Path>) -> String {
    let code = describe_io_code(error);
    let path = match path {
        Some(path) => {
            let name = path.to_string_lossy().replace('\\', "/");
            format!(" file={}", name.rsplit('/').next().unwrap_or(&name))
        }
        None => String::new(),
    };
    format!(
        "{code}{path}: {}",
        sanitize_record_error_paths(&error.to_string())
    )
}

/// The debug-log record of an audit event whose append failed after its transition committed.
/// The payload is masked exactly as the event log masks it (`redact_event_payload`), so the
/// fallback never writes what the log file itself would not.
fn lost_audit_event_log(task_id: &str, event: &PersistedTaskEvent, error: &StoreError) -> Value {
    serde_json::json!({
        "taskId": task_id,
        "type": &event.event_type,
        "payload": redact_event_payload(&event.payload),
        "error": describe_store_error(error),
    })
}

/// The error's code as upstream prints it: the platform errno name for the record-write
/// failures that matter here (`EPERM`, `EBUSY`, ...), else the kind with the raw OS number.
fn describe_io_code(error: &std::io::Error) -> String {
    match error.raw_os_error() {
        Some(errno) => errno_name(errno).map_or_else(
            || format!("{} (os error {errno})", error.kind()),
            str::to_string,
        ),
        None => error.kind().to_string(),
    }
}

#[cfg(unix)]
fn errno_name(errno: i32) -> Option<&'static str> {
    Some(match errno {
        1 => "EPERM",
        2 => "ENOENT",
        13 => "EACCES",
        16 => "EBUSY",
        17 => "EEXIST",
        20 => "ENOTDIR",
        21 => "EISDIR",
        28 => "ENOSPC",
        30 => "EROFS",
        _ => return None,
    })
}

#[cfg(windows)]
fn errno_name(errno: i32) -> Option<&'static str> {
    // The Win32 codes the sharing retry classifies, named as Node reports them.
    Some(match errno {
        2 | 3 => "ENOENT",
        5 => "EPERM",
        32 | 33 => "EBUSY",
        112 => "ENOSPC",
        _ => return None,
    })
}

#[cfg(not(any(unix, windows)))]
fn errno_name(_errno: i32) -> Option<&'static str> {
    None
}

pub fn describe_store_error(error: &StoreError) -> String {
    match error {
        StoreError::RecordWrite(message) => message.clone(),
        StoreError::Io(io) => describe_io_error(io, None),
        StoreError::Collision { path, .. } => format!(
            "collision file={}",
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        ),
        other => sanitize_record_error_paths(&other.to_string()),
    }
}

fn sanitize_record_error_paths(message: &str) -> String {
    // Basename every absolute-looking path so no host directory leaks into a spawn failure.
    // Each whitespace-delimited word is treated on its own: a `key=/abs/path` or `(/abs/path)`
    // token must not hide its path behind the fragment's prefix, so fragments are split at
    // separator characters and each one goes through the same basename rule.
    message
        .split_inclusive(|c: char| c.is_whitespace())
        .map(|word| {
            let body = word.trim_end();
            let tail = &word[body.len()..];
            let mut out = String::new();
            let mut fragment = body;
            let mut rest = body;
            while let Some((index, ch)) = rest
                .char_indices()
                .find(|(_, ch)| matches!(ch, '=' | '(' | '[' | ',' | ';'))
            {
                let (head, from_sep) = rest.split_at(index);
                out.push_str(&basename_fragment(head));
                out.push(ch);
                fragment = &from_sep[ch.len_utf8()..];
                rest = fragment;
            }
            out.push_str(&basename_fragment(fragment));
            out.push_str(tail);
            out
        })
        .collect()
}

fn basename_fragment(fragment: &str) -> String {
    let trimmed = fragment.trim_matches(|c| matches!(c, '"' | '\'' | '<' | '>' | ',' | ';'));
    let slashed = trimmed.replace('\\', "/");
    if slashed.starts_with('/') || (slashed.len() > 2 && slashed.as_bytes().get(1) == Some(&b':')) {
        slashed.rsplit('/').next().unwrap_or(trimmed).to_string()
    } else {
        fragment.to_string()
    }
}

/// The spawn-failure sidecar of a record path. A tombstone (`{id}.json.expunging`) resolves the
/// sidecar of the record it came from (`{id}.json.spawn-failed`): only `.expunging` is dropped,
/// as upstream `recordWritePath` does.
fn spawn_failure_path_for(path: &Path) -> PathBuf {
    let original = match path.to_string_lossy().strip_suffix(TOMBSTONE_SUFFIX) {
        Some(stem) => PathBuf::from(format!("{stem}.json")),
        None => path.to_path_buf(),
    };
    let mut name = original.as_os_str().to_os_string();
    name.push(".spawn-failed");
    PathBuf::from(name)
}

/// A listed record file resolved through the sidecars present in the same listing.
fn resolved_in(file: &Path, sidecars: &HashSet<PathBuf>) -> PathBuf {
    let sidecar = spawn_failure_path_for(file);
    if sidecars.contains(&sidecar) {
        sidecar
    } else {
        file.to_path_buf()
    }
}

/// The one sidecar rule every reader and writer uses: a record path resolves to its
/// spawn-failure sidecar only while the record itself exists. A crash between the two removals
/// in `remove_record` (primary first, per upstream's record-last ordering) or a tombstoned
/// primary leaves the sidecar behind; resolving it then would resurrect a deleted or expunging
/// task as an error record.
fn resolve_record_path(path: &Path) -> PathBuf {
    let sidecar = spawn_failure_path_for(path);
    if path.exists() && sidecar.exists() {
        sidecar
    } else {
        path.to_path_buf()
    }
}

fn read_record(path: &Path, warnings: &mut Vec<String>) -> Result<Option<TaskRecord>, StoreError> {
    let read_path = resolve_record_path(path);
    let text = match std::fs::read_to_string(&read_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    parse_record_text(path, &text, warnings)
}

fn parse_record_text(
    path: &Path,
    text: &str,
    warnings: &mut Vec<String>,
) -> Result<Option<TaskRecord>, StoreError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| StoreError::Parse(format!("JSON Parse error: {error}")))?;
    parse_task_record(&value, &path.to_string_lossy(), warnings)
        .map(Some)
        .map_err(StoreError::Parse)
}

#[cfg(test)]
mod slim_cache_tests {
    use super::*;
    use crate::state::{TaskRecordInput, create_task_record};

    #[test]
    fn cached_records_drop_heavy_fields_but_listed_records_keep_them() {
        let root = tempfile::tempdir().expect("state");
        let store = TaskRecordStore::new(&StateDirConfig {
            project_dir: root.path().into(),
            task_state_dir: None,
        });
        let mut record = create_task_record(
            TaskRecordInput {
                execution_mode: "in-process".into(),
                ..Default::default()
            },
            Some(0),
        )
        .expect("record");
        record.final_response = Some("R".repeat(8 * 1024));
        record.spawn_spec = Some(crate::state::TaskSpawnSpec::LegacyProcess {
            cwd: "/work".into(),
            extensions: None,
            member_env: None,
        });
        store.save(&record).expect("save");

        let first = store.list().expect("list").records;
        let second = store.list().expect("cached list").records;
        let found = store.find_record(|_| true).expect("find").expect("record");

        assert_eq!(first, vec![record.clone()]);
        assert_eq!(second, vec![record.clone()]);
        assert_eq!(found, record);
        let cache = store.list_cache.lock().expect("cache");
        let cached = cache.values().next().expect("cached entry");
        assert!(cached.slimmed);
        assert!(cached.record.final_response.is_none() && cached.record.spawn_spec.is_none());
    }
}

#[cfg(test)]
mod write_observer_tests {
    use super::*;
    use crate::state::{TaskRecordInput, create_task_record};
    use std::sync::{Arc, Mutex};

    #[test]
    fn observes_committed_status_and_preserves_mutation_callback_after_unlock() {
        // Given
        let root = tempfile::tempdir().expect("state");
        let store = TaskRecordStore::new(&StateDirConfig {
            project_dir: root.path().into(),
            task_state_dir: None,
        });
        let mut record = create_task_record(
            TaskRecordInput {
                execution_mode: "in-process".into(),
                ..Default::default()
            },
            Some(0),
        )
        .expect("record");
        store.save(&record).expect("save");
        let observed = Arc::new(Mutex::new(Vec::new()));
        let output = observed.clone();
        let reader = store.clone();
        store.set_write_listener(Some(Arc::new(move |record, previous| {
            assert_eq!(
                reader.load(&record.task_id).expect("read"),
                Some(record.clone())
            );
            assert!(
                !reader
                    .task_path(parse_task_id(&record.task_id).expect("id"))
                    .with_extension("json.lock")
                    .exists()
            );
            output
                .lock()
                .expect("edges")
                .push((previous, record.status));
        })));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = calls.clone();
        store.set_mutation_listener(Some(Arc::new(move || {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })));
        record.status = TaskStatus::Lost;
        record.terminal_at = Some(record.updated_at.clone());
        // When
        store.clone().replace(&record).expect("replace");
        // Then
        assert_eq!(
            *observed.lock().expect("edges"),
            vec![(Some(TaskStatus::Pending), TaskStatus::Lost)]
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn does_not_observe_failed_stale_or_unchanged_writes() {
        // Given
        let root = tempfile::tempdir().expect("state");
        let store = TaskRecordStore::new(&StateDirConfig {
            project_dir: root.path().into(),
            task_state_dir: None,
        });
        let record = create_task_record(
            TaskRecordInput {
                execution_mode: "in-process".into(),
                ..Default::default()
            },
            Some(0),
        )
        .expect("record");
        store.save(&record).expect("save");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = calls.clone();
        store.set_write_listener(Some(Arc::new(move |_, _| {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })));
        // When
        assert!(store.save(&record).is_err());
        store
            .mutate(&record.task_id, Clone::clone)
            .expect("unchanged");
        assert!(
            store
                .transition_expected_epoch(
                    &record.task_id,
                    &TaskTransition::Lose {
                        timestamp: record.updated_at.clone(),
                        error_message: "lost".into()
                    },
                    Some(1)
                )
                .expect("stale")
                .is_none()
        );
        // Then
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}

#[cfg(test)]
mod sidecar_path_tests {
    use super::*;

    #[test]
    fn a_record_and_its_tombstone_resolve_the_same_sidecar() {
        let dir = Path::new("/state/tasks");
        let sidecar = dir.join("st_00000001.json.spawn-failed");
        assert_eq!(
            spawn_failure_path_for(&dir.join("st_00000001.json")),
            sidecar
        );
        assert_eq!(
            spawn_failure_path_for(&dir.join("st_00000001.json.expunging")),
            sidecar
        );
    }

    #[test]
    fn a_listing_resolves_a_record_through_a_sidecar_of_the_same_listing() {
        let dir = Path::new("/state/tasks");
        let file = dir.join("st_00000001.json");
        let sidecar = dir.join("st_00000001.json.spawn-failed");
        let sidecars = HashSet::from([sidecar.clone()]);
        assert_eq!(resolved_in(&file, &sidecars), sidecar);
        let other = dir.join("st_00000002.json");
        assert_eq!(resolved_in(&other, &sidecars), other);
    }
}

#[cfg(test)]
mod orphan_sidecar_tests {
    use super::*;

    #[test]
    fn an_orphan_sidecar_without_its_primary_is_not_a_record() {
        let dir = tempfile::tempdir().expect("tempdir");
        let primary = dir.path().join("st_00000021.json");
        let sidecar = dir.path().join("st_00000021.json.spawn-failed");
        std::fs::write(&sidecar, "{}").expect("sidecar");
        assert_eq!(read_record(&primary, &mut Vec::new()).expect("read"), None);
    }
}

#[cfg(test)]
mod sanitize_tests {
    use super::*;

    #[test]
    fn absolute_paths_behind_separators_are_reduced_to_their_file_name() {
        assert_eq!(
            sanitize_record_error_paths("failed file=/home/user/state/st_1.json: denied"),
            "failed file=st_1.json: denied"
        );
        assert_eq!(
            sanitize_record_error_paths("open (/home/user/state/st_1.json) failed"),
            "open (st_1.json) failed"
        );
        assert_eq!(
            sanitize_record_error_paths("path [C:\\Users\\me\\st_1.json] missing"),
            "path [st_1.json] missing"
        );
        assert_eq!(
            sanitize_record_error_paths("plain words and 1270ms stay"),
            "plain words and 1270ms stay"
        );
    }
}

#[cfg(test)]
mod error_text_tests {
    use super::*;

    #[test]
    fn a_lost_audit_event_is_logged_with_the_event_logs_masking() {
        let event = PersistedTaskEvent {
            event_type: "fail".into(),
            payload: serde_json::json!({
                "error_message": "boom",
                "api_key": "sk-live-123",
                "nested": { "authorization": "Bearer abc" },
            }),
        };
        let error = StoreError::Io(std::io::Error::from(std::io::ErrorKind::NotFound));
        let logged = lost_audit_event_log("st_00000001", &event, &error);
        assert_eq!(logged["taskId"], "st_00000001");
        assert_eq!(logged["type"], "fail");
        assert_eq!(logged["payload"]["error_message"], "boom");
        assert_eq!(logged["payload"]["api_key"], "[REDACTED]");
        assert_eq!(logged["payload"]["nested"]["authorization"], "[REDACTED]");
        assert!(!logged.to_string().contains("sk-live-123"));
    }

    #[cfg(unix)]
    #[test]
    fn an_io_error_is_described_by_its_errno_name() {
        let held = std::io::Error::from_raw_os_error(1);
        assert!(
            describe_io_error(&held, Some(Path::new("/state/tasks/st_1.json")))
                .starts_with("EPERM file=st_1.json: "),
        );
        assert!(
            describe_store_error(&StoreError::Io(std::io::Error::from_raw_os_error(28)))
                .starts_with("ENOSPC: ")
        );
        // An errno without a name keeps its kind and raw number.
        assert!(
            describe_store_error(&StoreError::Io(std::io::Error::from_raw_os_error(99_999)))
                .contains("(os error 99999)")
        );
    }
}
