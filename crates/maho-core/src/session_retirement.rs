//! Session retirement (senpi `core/session-retirement.ts`, senpi#7577): a controller can retire a closed session so
//! no host restores it again. The marker lives in `<agentDir>/retired-sessions/<durable-id>.json`, keyed by the
//! transcript header; an absent directory means no retirements. The marker is not a boundary against another process
//! running as the same user: that process can write or remove it.

use crate::file_lock::HeldFileLock;
use crate::pending_input_journal::{FsJournalDurability, JournalDurability};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The store's directory inside the agent directory.
pub const RETIRED_SESSIONS_DIR: &str = "retired-sessions";
/// A marker larger than this is not one this store wrote.
const MARKER_MAX_BYTES: u64 = 4096;

/// A session id in the shape a transcript header names (senpi `assertValidSessionId` without the panic: a
/// malformed requested id names no marker).
fn is_valid_session_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    let alnum = |b: u8| b.is_ascii_alphanumeric();
    !bytes.is_empty()
        && alnum(bytes[0])
        && alnum(bytes[bytes.len() - 1])
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'.' || *b == b'_' || *b == b'-')
}

/// Why a session was retired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RetirementReason {
    Requested,
    Takeover,
}

impl RetirementReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::Takeover => "takeover",
        }
    }
    fn parse(value: &str) -> Option<Self> {
        match value {
            "requested" => Some(Self::Requested),
            "takeover" => Some(Self::Takeover),
            _ => None,
        }
    }
}

/// One retirement marker: when, and why.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionRetirement {
    #[serde(rename = "retiredAt")]
    pub retired_at: String,
    pub reason: RetirementReason,
}

/// A retirement fault: the markers it names are refused, never read as "not retired".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetirementFault {
    /// The session was retired; the payload is its marker.
    Retired(SessionRetirement),
    /// One marker is malformed or unreadable.
    MarkerUnavailable { marker: PathBuf },
    /// The store itself is unavailable.
    StoreUnavailable { store: PathBuf },
    /// The id is not a session id, so it names no marker and no path is ever built from it (senpi#7626).
    SessionHeaderUnavailable,
}

impl RetirementFault {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Retired(_) => "session_retired",
            Self::MarkerUnavailable { .. } | Self::SessionHeaderUnavailable => {
                "retirement_marker_unavailable"
            }
            Self::StoreUnavailable { .. } => "retirement_store_unavailable",
        }
    }
    /// The action that repairs this fault, for a `{ action, ... }` detail (senpi `locations`/`readSessionRetirement`).
    fn repair_action(&self) -> &'static str {
        match self {
            Self::Retired(_) => "repair_retirement_marker",
            Self::SessionHeaderUnavailable => "repair_session_header",
            Self::MarkerUnavailable { .. } => "repair_retirement_marker",
            Self::StoreUnavailable { .. } => "repair_retirement_store",
        }
    }
    /// The files this fault names, relative to the agent directory (senpi#7626): an RPC client may run on another
    /// machine, so its answer never carries this host's absolute path. `None` for a fault that names no file.
    pub fn relative_files(&self) -> Option<serde_json::Value> {
        match self {
            Self::MarkerUnavailable { marker } => {
                Some(serde_json::json!({ "marker": relative_marker_name(marker) }))
            }
            Self::StoreUnavailable { .. } => {
                Some(serde_json::json!({ "store": RETIRED_SESSIONS_DIR }))
            }
            Self::Retired(_) | Self::SessionHeaderUnavailable => None,
        }
    }
    /// The typed error data a single refusal carries (senpi `errorData`): the relative files and the repair action.
    pub fn detail(&self) -> serde_json::Value {
        // A `Retired` fault's detail is the marker record itself (`{ retiredAt, reason }`), which is no file name.
        if let Self::Retired(retirement) = self {
            return serde_json::to_value(retirement).unwrap_or_else(|_| serde_json::json!({}));
        }
        let mut detail = self
            .relative_files()
            .unwrap_or_else(|| serde_json::json!({}));
        if let Some(object) = detail.as_object_mut() {
            object.insert("action".into(), self.repair_action().into());
        }
        detail
    }
    /// The absolute store or marker path this host refused, for the host's own log only: never the client's answer.
    pub fn host_path(&self) -> Option<&Path> {
        match self {
            Self::Retired(_) | Self::SessionHeaderUnavailable => None,
            Self::MarkerUnavailable { marker } => Some(marker),
            Self::StoreUnavailable { store } => Some(store),
        }
    }
}

/// A failed retirement as an RPC client reads it (`errorData`) and as this host's log keeps it: raw error text names
/// host paths (senpi#7626 `describeRetirementFailure`).
pub struct RetirementFailure {
    pub error_data: serde_json::Value,
    pub host_log: String,
}

/// The code a close answers when the session has no transcript to record a retirement against (senpi
/// `retirement_write_failed`, narrowed to the one cause this host has).
pub const RETIREMENT_TRANSCRIPT_UNAVAILABLE: &str = "retirement_transcript_unavailable";

/// Describes a failed retirement for the two audiences that must never see the same text. The detail is computed
/// once and reused; a fault whose detail is not an object still names its code (senpi `{ detail: code, ...detail }`).
pub fn describe_retirement_failure(fault: &RetirementFault) -> RetirementFailure {
    let detail = fault.detail();
    // Computed once: the object is rebuilt for the answer, and the same value is what the host log quotes.
    let mut error_data = serde_json::Map::new();
    if let serde_json::Value::Object(object) = &detail {
        error_data = object.clone();
    }
    error_data.insert("detail".into(), fault.code().into());
    let error_data = serde_json::Value::Object(error_data);
    RetirementFailure {
        error_data,
        host_log: match fault.host_path() {
            Some(path) => format!("{} {} ({})", fault.code(), detail, path.display()),
            None => format!("{} {}", fault.code(), detail),
        },
    }
}

/// The marker's name as an answer may carry it: `<store>/<id>.json`, the part below the agent directory.
fn relative_marker_name(marker: &Path) -> String {
    let id = marker
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!("{RETIRED_SESSIONS_DIR}/{id}")
}

impl std::fmt::Display for RetirementFault {
    /// The full refusal, as this host's own log and a local caller read it: the code, the files it names and the
    /// repair action. A client's answer is built by [`describe_retirement_failure`], never from this text.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.code())?;
        let detail = self.detail();
        if detail.as_object().is_some_and(|object| !object.is_empty()) {
            write!(formatter, " {detail}")?;
        }
        if let Some(path) = self.host_path() {
            write!(formatter, " ({})", path.display())?;
        }
        Ok(())
    }
}

impl std::error::Error for RetirementFault {}

/// A malformed requested id names no marker (senpi `validId`).
fn valid_id(id: Option<&str>) -> Option<String> {
    let id = id?;
    is_valid_session_id(id).then(|| id.to_owned())
}

fn absent(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

fn store_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join(RETIRED_SESSIONS_DIR)
}

fn marker_file(agent_dir: &Path, id: &str) -> PathBuf {
    store_dir(agent_dir).join(format!("{id}.json"))
}

/// The recorded retirement of `id`, or `None` when it was never retired. A malformed marker or an inaccessible
/// store is an error, never an absence (senpi `readSessionRetirement`).
///
/// An id that is not a session id names no marker and reads as not retired here: this is the READING contract, so a
/// single transcript with a damaged header id can never fail a `list_sessions` or an open that only asks "is this
/// identity retired?". A caller that must refuse such an identity outright (the handover restore, which would
/// otherwise reopen a park whose identity it could not prove) asks [`read_session_retirement_for_repair`].
pub fn read_session_retirement(
    agent_dir: &Path,
    id: &str,
) -> Result<Option<SessionRetirement>, RetirementFault> {
    if valid_id(Some(id)).is_none() {
        return Ok(None);
    }
    read_marker(agent_dir, id)
}

/// [`read_session_retirement`], except that an id which is not a session id is refused for that identity alone with
/// `retirement_marker_unavailable` and `{ action: "repair_session_header" }` (senpi#7626): no path is ever built from
/// it. The handover restore uses this so it never reopens a park whose identity could not be settled.
pub fn read_session_retirement_for_repair(
    agent_dir: &Path,
    id: &str,
) -> Result<Option<SessionRetirement>, RetirementFault> {
    if valid_id(Some(id)).is_none() {
        return Err(RetirementFault::SessionHeaderUnavailable);
    }
    read_marker(agent_dir, id)
}

/// [`read_session_retirement`] for every id of one listing (senpi `readSessionRetirements`, senpi#8801): each id reads
/// as it would alone, but the store is checked once and a marker is read only where the store exists, so a listing of
/// N sessions on a host with no retired session reads one directory entry, not N. An id that is not a session id is
/// left out, as it reads as not retired alone; a listing with no session id at all never touches the store. The first
/// fault, in `ids` order, refuses the whole read.
pub fn read_session_retirements<'a>(
    agent_dir: &Path,
    ids: impl IntoIterator<Item = &'a str>,
) -> Result<std::collections::HashMap<String, SessionRetirement>, RetirementFault> {
    let ids: Vec<&str> = ids
        .into_iter()
        .filter(|id| is_valid_session_id(id))
        .collect();
    let mut found = std::collections::HashMap::new();
    if ids.is_empty() || !store_readable(agent_dir)? {
        return Ok(found);
    }
    for id in ids {
        if let Some(retirement) = read_stored_marker(agent_dir, id)? {
            found.insert(id.to_owned(), retirement);
        }
    }
    Ok(found)
}

fn read_marker(agent_dir: &Path, id: &str) -> Result<Option<SessionRetirement>, RetirementFault> {
    if !store_readable(agent_dir)? {
        return Ok(None);
    }
    read_stored_marker(agent_dir, id)
}

/// Whether the retirement store exists; a store that exists but cannot be read is a fault, not an absence.
fn store_readable(agent_dir: &Path) -> Result<bool, RetirementFault> {
    let store = store_dir(agent_dir);
    match store_health(&store) {
        Ok(()) => Ok(true),
        Err(absent_store) if absent_store => Ok(false),
        Err(_) => Err(RetirementFault::StoreUnavailable { store }),
    }
}

/// `id`'s marker in a store [`store_readable`] found.
fn read_stored_marker(
    agent_dir: &Path,
    id: &str,
) -> Result<Option<SessionRetirement>, RetirementFault> {
    let marker = marker_file(agent_dir, id);
    let invalid = || RetirementFault::MarkerUnavailable {
        marker: marker.clone(),
    };
    let stat = match std::fs::symlink_metadata(&marker) {
        Ok(stat) => stat,
        Err(error) if absent(&error) => return Ok(None),
        Err(_) => return Err(invalid()),
    };
    if !stat.is_file() || stat.len() > MARKER_MAX_BYTES {
        return Err(invalid());
    }
    let text = std::fs::read_to_string(&marker).map_err(|_| invalid())?;
    let value: serde_json::Value = serde_json::from_str(&text).map_err(|_| invalid())?;
    let reason = value["reason"]
        .as_str()
        .and_then(RetirementReason::parse)
        .ok_or_else(invalid)?;
    let retired_at = value["retiredAt"].as_str().ok_or_else(invalid)?;
    if value["version"] != serde_json::json!(1)
        || retired_at.is_empty()
        || chrono::DateTime::parse_from_rfc3339(retired_at)
            .map(|instant| instant.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string() != retired_at)
            .unwrap_or(true)
    {
        return Err(invalid());
    }
    Ok(Some(SessionRetirement {
        retired_at: retired_at.to_owned(),
        reason,
    }))
}

/// Whether the store directory reads as a store at all: `Ok(())` when it exists and is a readable directory,
/// `Err(true)` when it is merely absent.
fn store_health(store: &Path) -> Result<(), bool> {
    let stat = match std::fs::symlink_metadata(store) {
        Ok(stat) => stat,
        Err(error) if absent(&error) => return Err(true),
        Err(_) => return Err(false),
    };
    if !stat.is_dir() {
        return Err(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if stat.mode() & 0o444 == 0 || stat.mode() & 0o111 == 0 {
            return Err(false);
        }
    }
    Ok(())
}

/// Serializes retirement and physical open for one durable identity across independent processes (senpi
/// `lockRetirement`): the lock is the marker file itself, taken before any marker write or removal it guards.
pub struct RetirementLock {
    agent_dir: PathBuf,
    id: String,
    held: HeldFileLock,
    guard: crate::lockfile_policy::LockGuard,
    /// senpi#8819 `syncPath(path, kind)`: a marker flushes through a writable handle (Windows refuses a read-only
    /// flush), and a directory flushes only off Windows, which cannot open a directory as a file.
    durability: FsJournalDurability,
}

impl RetirementLock {
    /// Takes `id`'s retirement lock, creating the store (0700, fsynced) when this call did.
    pub async fn acquire(agent_dir: PathBuf, id: String) -> Result<Self, RetirementFault> {
        Self::acquire_with(agent_dir, id, FsJournalDurability::default()).await
    }

    async fn acquire_with(
        agent_dir: PathBuf,
        id: String,
        durability: FsJournalDurability,
    ) -> Result<Self, RetirementFault> {
        let store = store_dir(&agent_dir);
        let unavailable = || RetirementFault::StoreUnavailable {
            store: store.clone(),
        };
        let created = match std::fs::create_dir(&store) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _set =
                        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o700));
                }
                true
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
            Err(_) => return Err(unavailable()),
        };
        if created && durability.sync_directory(&agent_dir).is_err() {
            // An existing store reads as already flushed, so the unflushed one this call made goes away and the
            // next caller creates and flushes it again. A concurrent caller's marker keeps it (non-recursive).
            let _removed = std::fs::remove_dir(&store);
            return Err(unavailable());
        }
        let marker = marker_file(&agent_dir, &id);
        let marker_path = marker.to_string_lossy().into_owned();
        let (guard, held) = crate::file_lock::lock_with_loss_handling(
            &marker_path,
            Some(Arc::new(move |_lost| {
                eprintln!(
                    "senpi retirement lock lost before release: {}",
                    marker.display()
                );
            })),
        )
        .await
        .map_err(|_| unavailable())?;
        Ok(Self {
            agent_dir,
            id,
            held,
            guard,
            durability,
        })
    }

    pub fn read(&self) -> Result<Option<SessionRetirement>, RetirementFault> {
        read_marker(&self.agent_dir, &self.id)
    }

    /// Writes `retirement` as `id`'s marker (atomically, then fsyncs marker and store). A lost lock refuses the
    /// write (senpi `held.assertHeld()`).
    pub fn persist(&self, retirement: &SessionRetirement) -> Result<(), RetirementFault> {
        self.held
            .assert_held()
            .map(|_| ())
            .map_err(|_| RetirementFault::StoreUnavailable {
                store: store_dir(&self.agent_dir),
            })?;
        let store = store_dir(&self.agent_dir);
        let unavailable = || RetirementFault::StoreUnavailable {
            store: store.clone(),
        };
        let marker = marker_file(&self.agent_dir, &self.id);
        let record = serde_json::json!({
            "version": 1,
            "retiredAt": retirement.retired_at,
            "reason": retirement.reason.as_str(),
        });
        write_marker(&marker, &record).map_err(|_| unavailable())?;
        self.durability
            .sync_file(&marker)
            .map_err(|_| unavailable())?;
        self.durability
            .sync_directory(&store)
            .map_err(|_| unavailable())
    }

    /// Removes the marker.
    pub fn clear(&self) -> Result<(), RetirementFault> {
        self.held
            .assert_held()
            .map(|_| ())
            .map_err(|_| RetirementFault::StoreUnavailable {
                store: store_dir(&self.agent_dir),
            })?;
        let store = store_dir(&self.agent_dir);
        match std::fs::remove_file(marker_file(&self.agent_dir, &self.id)) {
            Ok(()) => self
                .durability
                .sync_directory(&store)
                .map_err(|_| RetirementFault::StoreUnavailable { store }),
            Err(error) if absent(&error) => Ok(()),
            Err(_) => Err(RetirementFault::StoreUnavailable { store }),
        }
    }

    /// Records the retirement unless it is already recorded; the earlier record wins.
    pub fn record(&self, reason: RetirementReason) -> Result<SessionRetirement, RetirementFault> {
        if let Some(existing) = self.read()? {
            return Ok(existing);
        }
        let retirement = SessionRetirement {
            retired_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            reason,
        };
        self.persist(&retirement)?;
        Ok(retirement)
    }

    pub fn release(self) -> Result<(), String> {
        self.held.release();
        drop(self.guard);
        Ok(())
    }
}

/// Stages `record` beside `marker` and renames it over it, so a reader never sees a torn marker - the same
/// contract the daemon state writer gives the host's own files (senpi `writeJsonAtomic`).
fn write_marker(marker: &Path, record: &serde_json::Value) -> io::Result<()> {
    use std::io::Write;
    let temporary = std::path::PathBuf::from(format!(
        "{}.{}.{}.tmp",
        marker.display(),
        std::process::id(),
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    let write = (|| -> io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        writeln!(file, "{record}")?;
        std::fs::rename(&temporary, marker)
    })();
    if write.is_err() {
        let _removed = std::fs::remove_file(&temporary);
    }
    write
}

/// Why a retirement could not be recorded: the store refused it (a typed fault) or the session has no transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetirementWriteError {
    Fault(RetirementFault),
    /// No transcript with a durable header: nothing can be retired for this session.
    NoTranscript,
}

impl std::fmt::Display for RetirementWriteError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // The fault's own text names the code, the files and the repair action, so a local caller still has what
            // it needs to repair the store.
            Self::Fault(fault) => write!(formatter, "{fault}"),
            Self::NoTranscript => formatter
                .write_str("Retirement requires a session transcript with a durable header"),
        }
    }
}

/// Retires a transcript without starting its host or loading its extensions (senpi `retireSession`). Does not stop a
/// live turn. With no transcript path (a memory-only session) it answers `memory_only`.
pub async fn retire_session(
    agent_dir: &Path,
    session_path: Option<&str>,
    reason: RetirementReason,
) -> Result<RetirementOutcome, String> {
    record_retirement(agent_dir, session_path, reason)
        .await
        .map_err(|error| error.to_string())
}

/// [`retire_session`] with the refusal kept typed, so an RPC answer can carry its code and relative detail instead of
/// raw error text (senpi#7626).
pub async fn record_retirement(
    agent_dir: &Path,
    session_path: Option<&str>,
    reason: RetirementReason,
) -> Result<RetirementOutcome, RetirementWriteError> {
    let Some(session_path) = session_path else {
        return Ok(RetirementOutcome::MemoryOnly);
    };
    let Some(id) = session_id_from_file(session_path) else {
        return Err(RetirementWriteError::NoTranscript);
    };
    let lock = RetirementLock::acquire(agent_dir.to_path_buf(), id)
        .await
        .map_err(RetirementWriteError::Fault)?;
    let outcome = lock.record(reason);
    let _released = lock.release();
    outcome
        .map(RetirementOutcome::Retired)
        .map_err(RetirementWriteError::Fault)
}

/// What [`retire_session`] answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetirementOutcome {
    Retired(SessionRetirement),
    /// No transcript path: nothing to retire.
    MemoryOnly,
}

/// The durable id a transcript file's header names, or nothing.
pub fn session_id_from_file(session_path: &str) -> Option<String> {
    let text = std::fs::read_to_string(session_path).ok()?;
    for line in text.lines().take(64) {
        if line.trim().is_empty() {
            continue;
        }
        let entry: serde_json::Value = serde_json::from_str(line).ok()?;
        if entry["type"] != "session" {
            continue;
        }
        // The header is untrusted text: only a well-formed id names a marker.
        return valid_id(entry["id"].as_str());
    }
    None
}

/// Holds the identity across physical admission and consumes its marker only at the successful reply
/// (senpi `admitRetirement`).
pub struct RetirementAdmission {
    lock: Option<RetirementLock>,
    recorded: Option<SessionRetirement>,
    consuming: bool,
}

impl RetirementAdmission {
    /// `explicit` (an `open_session` with `reopenRetired: true`) admits a retired session and consumes the marker
    /// on success; ordinary opens of a retired session are refused `session_retired`.
    pub async fn admit(
        agent_dir: Option<&Path>,
        session_path: Option<&str>,
        durable_session_id: Option<&str>,
        explicit: bool,
    ) -> Result<Option<Self>, RetirementFault> {
        let Some(agent_dir) = agent_dir else {
            return Ok(None);
        };
        let id = session_path
            .and_then(session_id_from_file)
            .or_else(|| valid_id(durable_session_id));
        let Some(id) = id else {
            // A fresh open has no identity to check yet, but may not claim a working store when the store itself
            // is broken.
            let store = store_dir(agent_dir);
            if let Err(absent_store) = store_health(&store)
                && !absent_store
            {
                return Err(RetirementFault::StoreUnavailable { store });
            }
            return Ok(None);
        };
        let lock = RetirementLock::acquire(agent_dir.to_path_buf(), id.clone()).await?;
        let recorded = match lock.read() {
            Ok(recorded) => recorded,
            Err(fault) => {
                let _released = lock.release();
                return Err(fault);
            }
        };
        let recorded = match (recorded, explicit) {
            (Some(retired), false) => {
                let fault = RetirementFault::Retired(retired);
                let _released = lock.release();
                return Err(fault);
            }
            (recorded, _) => recorded,
        };
        Ok(Some(Self {
            lock: Some(lock),
            recorded,
            consuming: false,
        }))
    }

    /// The durable id this admission locked (senpi `admitRetirement().id`), when one was derived from the
    /// session path or the requested id. `None` for a fresh open with no identity yet.
    pub fn id(&self) -> Option<String> {
        self.lock.as_ref().map(|lock| lock.id.clone())
    }

    /// The opened session is still the identity this admission locked.
    pub fn check(&self, actual_id: Option<&str>) -> Result<(), String> {
        let expected = self.lock.as_ref().and_then(|lock| valid_id(Some(&lock.id)));
        match (actual_id, expected) {
            (Some(actual), Some(expected)) if actual != expected => Err(format!(
                "session identity changed during retirement admission: {actual} is not {expected}"
            )),
            _ => Ok(()),
        }
    }

    /// The open succeeded: consume the marker.
    pub fn consume(&mut self) -> Result<(), RetirementFault> {
        if self.recorded.is_none() {
            return Ok(());
        }
        self.consuming = true;
        match &self.lock {
            Some(lock) => lock.clear(),
            None => Ok(()),
        }
    }

    /// The open failed: put a consumed marker back, then release the lock.
    pub fn rollback(self) -> Result<(), RetirementFault> {
        let outcome = if self.consuming {
            match (&self.lock, &self.recorded) {
                (Some(lock), Some(recorded)) => lock.persist(recorded),
                _ => Ok(()),
            }
        } else {
            Ok(())
        };
        let _released = self.release();
        outcome
    }

    pub fn release(mut self) -> Result<(), String> {
        match self.lock.take() {
            Some(lock) => lock.release(),
            None => Ok(()),
        }
    }
}

impl Drop for RetirementAdmission {
    fn drop(&mut self) {
        if let Some(lock) = self.lock.take() {
            let _released = lock.release();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transcript(dir: &Path, id: &str) -> String {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(format!("{id}.jsonl"));
        std::fs::write(
            &path,
            format!(
                "{{\"type\":\"session\",\"version\":3,\"id\":\"{id}\",\"timestamp\":\"1970-01-01T00:00:00.000Z\",\"cwd\":\"/tmp\"}}\n"
            ),
        )
        .unwrap();
        path.to_string_lossy().into_owned()
    }

    /// 7577-retired-session-restore.test.ts "distinguishes absent, damaged marker and inaccessible store without
    /// marking other identities".
    #[tokio::test]
    async fn absent_damaged_and_inaccessible_are_distinct_faults() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path();
        assert_eq!(read_session_retirement(agent_dir, "one").unwrap(), None);
        let store = store_dir(agent_dir);
        std::fs::create_dir(&store).unwrap();
        std::fs::write(store.join("one.json"), "{").unwrap();
        let fault = read_session_retirement(agent_dir, "one").unwrap_err();
        assert_eq!(fault.code(), "retirement_marker_unavailable");
        // senpi#7626: the answer names the marker relative to the agent dir; only the host log carries the path.
        assert_eq!(fault.detail()["marker"], "retired-sessions/one.json");
        assert_eq!(fault.host_path(), Some(store.join("one.json").as_path()));
        assert!(
            describe_retirement_failure(&fault)
                .host_log
                .contains("one.json")
        );
        assert_eq!(read_session_retirement(agent_dir, "two").unwrap(), None);
        std::fs::remove_dir_all(&store).unwrap();
        std::fs::write(&store, "not a directory").unwrap();
        let unavailable = read_session_retirement(agent_dir, "two").unwrap_err();
        assert_eq!(unavailable.code(), "retirement_store_unavailable");
        assert_eq!(unavailable.detail()["store"], RETIRED_SESSIONS_DIR);
        assert_eq!(unavailable.host_path(), Some(store.as_path()));
        assert_eq!(
            retire_session(agent_dir, None, RetirementReason::Requested)
                .await
                .unwrap(),
            RetirementOutcome::MemoryOnly
        );
    }

    /// senpi#8801 `readSessionRetirements`: one listing's ids read exactly as each would alone (absent store, marked,
    /// unmarked, a non-session id, a damaged marker, an unusable store), with the store checked once for all of them.
    #[test]
    fn a_batch_read_answers_each_id_as_a_single_read_would() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path();
        let ids = ["one", "two", "../escape"];
        assert!(read_session_retirements(agent_dir, ids).unwrap().is_empty());

        let store = store_dir(agent_dir);
        std::fs::create_dir(&store).unwrap();
        std::fs::write(
            store.join("one.json"),
            r#"{"version":1,"reason":"takeover","retiredAt":"1970-01-01T00:00:00.000Z"}"#,
        )
        .unwrap();
        let marked = SessionRetirement {
            retired_at: "1970-01-01T00:00:00.000Z".to_owned(),
            reason: RetirementReason::Takeover,
        };
        let found = read_session_retirements(agent_dir, ids).unwrap();
        assert_eq!(
            found,
            std::collections::HashMap::from([("one".to_owned(), marked)])
        );
        for id in ids {
            assert_eq!(
                read_session_retirement(agent_dir, id).unwrap(),
                found.get(id).cloned()
            );
        }

        std::fs::write(store.join("two.json"), "{").unwrap();
        let damaged = read_session_retirements(agent_dir, ids).unwrap_err();
        assert_eq!(
            damaged,
            read_session_retirement(agent_dir, "two").unwrap_err()
        );
        assert_eq!(damaged.host_path(), Some(store.join("two.json").as_path()));

        std::fs::remove_dir_all(&store).unwrap();
        std::fs::write(&store, "not a directory").unwrap();
        let unavailable = read_session_retirements(agent_dir, ids).unwrap_err();
        assert_eq!(unavailable.code(), "retirement_store_unavailable");
        assert_eq!(unavailable.host_path(), Some(store.as_path()));
        // A listing that names no session id never reads the store, as none of its single reads would.
        assert!(
            read_session_retirements(agent_dir, ["../escape"])
                .unwrap()
                .is_empty()
        );
        assert!(
            read_session_retirements(agent_dir, Vec::<&str>::new())
                .unwrap()
                .is_empty()
        );
    }

    /// A transcript whose header id is path-shaped names no marker, so a retirement can never reach outside the store.
    /// The READING contract treats such an id as "never retired" (senpi#7626: one damaged header must never fail a
    /// whole listing); only the caller that must refuse it (the handover restore) asks for the refusal.
    #[test]
    fn a_path_shaped_header_id_names_no_marker_and_only_the_repair_read_refuses_it() {
        let temp = tempfile::tempdir().unwrap();
        let hostile = temp.path().join("hostile.jsonl");
        std::fs::write(
            &hostile,
            "{\"type\":\"session\",\"version\":3,\"id\":\"../escape\",\"timestamp\":\"1970-01-01T00:00:00.000Z\",\"cwd\":\"/tmp\"}\n",
        )
        .unwrap();
        assert_eq!(session_id_from_file(&hostile.to_string_lossy()), None);
        for id in ["../escape", "a/b", "not a session id", ""] {
            // A reader asks "is this identity retired?" and a name that is no session id is not retired.
            assert_eq!(read_session_retirement(temp.path(), id).unwrap(), None);
            // The restore refuses that identity alone, and builds no path from it.
            let fault = read_session_retirement_for_repair(temp.path(), id).unwrap_err();
            assert_eq!(fault.code(), "retirement_marker_unavailable");
            assert_eq!(
                fault.detail(),
                serde_json::json!({"action": "repair_session_header"})
            );
            assert_eq!(fault.host_path(), None);
            assert!(
                !fault
                    .to_string()
                    .contains(temp.path().to_string_lossy().as_ref())
            );
        }
    }

    /// senpi#7626 `describeRetirementFailure`: the client reads `{ detail: code, ...relative files }` and the host log
    /// keeps the absolute path; a fault whose detail is no object still names its code.
    #[test]
    fn a_described_failure_separates_the_client_answer_from_the_host_log() {
        let temp = tempfile::tempdir().unwrap();
        let store = store_dir(temp.path());
        std::fs::create_dir(&store).unwrap();
        std::fs::write(store.join("one.json"), "{").unwrap();
        let fault = read_session_retirement(temp.path(), "one").unwrap_err();
        let described = describe_retirement_failure(&fault);
        assert_eq!(
            described.error_data,
            serde_json::json!({
                "detail": "retirement_marker_unavailable",
                "marker": "retired-sessions/one.json",
                "action": "repair_retirement_marker",
            })
        );
        assert!(
            !described
                .error_data
                .to_string()
                .contains(temp.path().to_string_lossy().as_ref())
        );
        assert!(described.host_log.contains("one.json"));
        assert!(
            described
                .host_log
                .contains(&store.join("one.json").display().to_string())
        );
        // The Retired payload is itself the detail: a described one still carries the marker's record and its code.
        let retired = RetirementFault::Retired(SessionRetirement {
            retired_at: "1970-01-01T00:00:00.000Z".into(),
            reason: RetirementReason::Requested,
        });
        assert_eq!(
            describe_retirement_failure(&retired).error_data,
            serde_json::json!({
                "detail": "session_retired",
                "retiredAt": "1970-01-01T00:00:00.000Z",
                "reason": "requested",
            })
        );
    }

    /// A local caller of the public `retire_session` keeps the files and the repair action it needs: `Display` names
    /// them, and the code is still the first word.
    #[tokio::test]
    async fn a_local_retirement_failure_names_its_marker_and_repair() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let path = transcript(temp.path(), "repair-me");
        std::fs::create_dir_all(store_dir(&agent_dir)).unwrap();
        std::fs::write(store_dir(&agent_dir).join("repair-me.json"), "{").unwrap();

        let described = record_retirement(&agent_dir, Some(&path), RetirementReason::Requested)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            described.starts_with("retirement_marker_unavailable"),
            "{described}"
        );
        assert!(
            described.contains("retired-sessions/repair-me.json"),
            "{described}"
        );
        assert!(
            described.contains("repair_retirement_marker"),
            "{described}"
        );
        assert!(
            described.contains(
                &agent_dir
                    .join("retired-sessions")
                    .join("repair-me.json")
                    .display()
                    .to_string()
            ),
            "the local caller still reads the host path: {described}"
        );
    }

    /// 7577 "keeps retirement through ordinary and failed opens; only an explicit successful reopen consumes it":
    /// the store half - a plain admission is refused `session_retired`, an explicit one consumes on success and
    /// rolls back on failure.
    #[tokio::test]
    async fn an_ordinary_admission_is_refused_and_an_explicit_one_consumes_only_on_success() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        // The store directory is created under an agent dir that already exists.
        std::fs::create_dir_all(&agent_dir).unwrap();
        let path = transcript(temp.path(), "retirement-control");
        let marker = retire_session(&agent_dir, Some(&path), RetirementReason::Takeover)
            .await
            .unwrap();
        let RetirementOutcome::Retired(marker) = marker else {
            panic!("retired");
        };
        assert_eq!(
            retire_session(&agent_dir, Some(&path), RetirementReason::Takeover)
                .await
                .unwrap(),
            RetirementOutcome::Retired(marker.clone())
        );
        assert_eq!(
            RetirementAdmission::admit(Some(&agent_dir), Some(&path), None, false)
                .await
                .err(),
            Some(RetirementFault::Retired(marker.clone()))
        );
        // A failed explicit open rolls the marker back.
        let failed = RetirementAdmission::admit(Some(&agent_dir), Some(&path), None, true)
            .await
            .unwrap()
            .expect("admitted");
        assert_eq!(failed.recorded, Some(marker.clone()));
        failed.rollback().unwrap();
        assert_eq!(
            read_session_retirement(&agent_dir, "retirement-control").unwrap(),
            Some(marker.clone())
        );
        // A successful explicit open consumes it.
        let mut admitted = RetirementAdmission::admit(Some(&agent_dir), Some(&path), None, true)
            .await
            .unwrap()
            .expect("admitted");
        admitted.check(Some("retirement-control")).unwrap();
        admitted.consume().unwrap();
        // The successful open only releases its lock: a rollback would put the consumed marker back.
        admitted.release().unwrap();
        assert_eq!(
            read_session_retirement(&agent_dir, "retirement-control").unwrap(),
            None
        );
    }

    /// senpi#8819 8818-windows-retirement.test.ts: under Windows handle rules (no directory opens as a file, no
    /// flush through a read-only handle) the first lock creates the store and its marker still persists and clears;
    /// the same handles under the POSIX rule refuse the store instead of skipping its flush.
    #[tokio::test]
    async fn a_fresh_store_admits_the_first_session_under_windows_handle_rules() {
        fn windows_handles(path: &Path, write: bool) -> io::Result<std::fs::File> {
            if path.is_dir() {
                return Err(io::Error::other("Cannot open a directory as a file"));
            }
            if !write {
                return Err(io::Error::other("FlushFileBuffers needs write access"));
            }
            crate::pending_input_journal::open_journal_file(path, write)
        }
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let windows = crate::pending_input_journal::fs_journal_durability(true, windows_handles);
        let lock = RetirementLock::acquire_with(agent_dir.clone(), "first-open".into(), windows)
            .await
            .unwrap();
        assert!(store_dir(&agent_dir).is_dir());
        let recorded = lock.record(RetirementReason::Requested).unwrap();
        assert_eq!(lock.read().unwrap(), Some(recorded));
        lock.clear().unwrap();
        assert_eq!(lock.read().unwrap(), None);
        lock.release().unwrap();

        let posix_agent_dir = temp.path().join("posix");
        std::fs::create_dir_all(&posix_agent_dir).unwrap();
        let posix = crate::pending_input_journal::fs_journal_durability(false, windows_handles);
        let refused =
            RetirementLock::acquire_with(posix_agent_dir.clone(), "first-open".into(), posix)
                .await
                .err();
        assert_eq!(
            refused,
            Some(RetirementFault::StoreUnavailable {
                store: store_dir(&posix_agent_dir),
            })
        );
        assert!(!store_dir(&posix_agent_dir).exists());
        let posix_retry =
            crate::pending_input_journal::fs_journal_durability(false, windows_handles);
        let retried =
            RetirementLock::acquire_with(posix_agent_dir.clone(), "first-open".into(), posix_retry)
                .await
                .err();
        assert_eq!(
            retried,
            Some(RetirementFault::StoreUnavailable {
                store: store_dir(&posix_agent_dir),
            })
        );
    }

    /// A marker or store flush that fails after the marker write or removal refuses the operation instead of
    /// reporting it durable.
    #[tokio::test]
    async fn a_failed_marker_or_store_flush_refuses_record_and_clear() {
        fn no_handles(_: &Path, _: bool) -> io::Result<std::fs::File> {
            Err(io::Error::other("open refused"))
        }
        fn no_directory_handles(path: &Path, write: bool) -> io::Result<std::fs::File> {
            if path.is_dir() {
                return Err(io::Error::other("directory open refused"));
            }
            crate::pending_input_journal::open_journal_file(path, write)
        }
        let temp = tempfile::tempdir().unwrap();

        let marker_agent_dir = temp.path().join("marker");
        std::fs::create_dir_all(&marker_agent_dir).unwrap();
        let no_file_flush = crate::pending_input_journal::fs_journal_durability(true, no_handles);
        let lock =
            RetirementLock::acquire_with(marker_agent_dir.clone(), "retired".into(), no_file_flush)
                .await
                .unwrap();
        assert_eq!(
            lock.record(RetirementReason::Requested).err(),
            Some(RetirementFault::StoreUnavailable {
                store: store_dir(&marker_agent_dir),
            })
        );
        lock.release().unwrap();

        let store_agent_dir = temp.path().join("store");
        std::fs::create_dir_all(store_dir(&store_agent_dir)).unwrap();
        let no_directory_flush =
            crate::pending_input_journal::fs_journal_durability(false, no_directory_handles);
        let lock = RetirementLock::acquire_with(
            store_agent_dir.clone(),
            "retired".into(),
            no_directory_flush,
        )
        .await
        .unwrap();
        let refused = Some(RetirementFault::StoreUnavailable {
            store: store_dir(&store_agent_dir),
        });
        assert_eq!(lock.record(RetirementReason::Requested).err(), refused);
        assert!(lock.read().unwrap().is_some());
        assert_eq!(lock.clear().err(), refused);
        assert_eq!(lock.read().unwrap(), None);
        lock.release().unwrap();
    }
}
