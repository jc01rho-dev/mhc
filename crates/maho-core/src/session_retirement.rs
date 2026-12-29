//! Session retirement (senpi `core/session-retirement.ts`, senpi#7577): a controller can retire a closed session so
//! no host restores it again. The marker lives in `<agentDir>/retired-sessions/<durable-id>.json`, keyed by the
//! transcript header; an absent directory means no retirements. The marker is not a boundary against another process
//! running as the same user: that process can write or remove it.

use crate::pending_input_journal::{FsJournalDurability, JournalDurability};
use std::io;
use std::path::{Path, PathBuf};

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
    /// Lock contention outlasting the bounded wait, or a lock this admission no longer owns
    /// (senpi#8969). Same client code as [`Self::StoreUnavailable`], but the action tells the caller
    /// to check the retirement store and retry rather than repair it.
    LockUnavailable { store: PathBuf },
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
            Self::StoreUnavailable { .. } | Self::LockUnavailable { .. } => {
                "retirement_store_unavailable"
            }
        }
    }
    /// The action that repairs this fault, for a `{ action, ... }` detail (senpi `locations`/`readSessionRetirement`).
    fn repair_action(&self) -> &'static str {
        match self {
            Self::Retired(_) => "repair_retirement_marker",
            Self::SessionHeaderUnavailable => "repair_session_header",
            Self::MarkerUnavailable { .. } => "repair_retirement_marker",
            Self::StoreUnavailable { .. } => "repair_retirement_store",
            Self::LockUnavailable { .. } => "check_retirement_store_and_retry",
        }
    }
    /// The files this fault names, relative to the agent directory (senpi#7626): an RPC client may run on another
    /// machine, so its answer never carries this host's absolute path. `None` for a fault that names no file.
    pub fn relative_files(&self) -> Option<serde_json::Value> {
        match self {
            Self::MarkerUnavailable { marker } => {
                Some(serde_json::json!({ "marker": relative_marker_name(marker) }))
            }
            Self::StoreUnavailable { .. } | Self::LockUnavailable { .. } => {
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
            Self::StoreUnavailable { store } | Self::LockUnavailable { store } => Some(store),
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
    /// `<store>/<id>.json.lock`, the single owner-record file (senpi#8969).
    lock_path: PathBuf,
    /// The record this acquisition published; release/assert compare it verbatim.
    owner: String,
    /// Set once the owner record is handed back, so the drop releases it exactly once.
    released: bool,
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
        // senpi#8969: the owner protocol lives at the same `<marker>.lock` path the old directory lock used.
        let mut lock_os = marker.as_os_str().to_os_string();
        lock_os.push(".lock");
        let lock_path = PathBuf::from(lock_os);
        let owner = take_retirement_lock(&lock_path).await.map_err(|error| {
            if crate::lockfile_policy::is_lock_error(&error) {
                RetirementFault::LockUnavailable {
                    store: store.clone(),
                }
            } else {
                unavailable()
            }
        })?;
        Ok(Self {
            agent_dir,
            id,
            lock_path,
            owner,
            released: false,
            durability,
        })
    }

    pub fn read(&self) -> Result<Option<SessionRetirement>, RetirementFault> {
        read_marker(&self.agent_dir, &self.id)
    }

    /// senpi#8969 `assertHeld`: the lock file must still hold this acquisition's exact record. A
    /// released, replaced or stolen lock refuses the commit with the retry/check action.
    fn assert_held(&self) -> Result<(), RetirementFault> {
        let current = std::fs::read_to_string(&self.lock_path).unwrap_or_default();
        if current != self.owner {
            return Err(RetirementFault::LockUnavailable {
                store: store_dir(&self.agent_dir),
            });
        }
        Ok(())
    }

    /// Writes `retirement` as `id`'s marker (atomically, then fsyncs marker and store). A lost lock refuses the
    /// write (senpi `held.assertHeld()`).
    pub fn persist(&self, retirement: &SessionRetirement) -> Result<(), RetirementFault> {
        self.assert_held()?;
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
        self.assert_held()?;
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

    pub fn release(mut self) -> Result<(), String> {
        self.released = true;
        release_retirement_lock(&self.lock_path, &self.owner);
        Ok(())
    }
}

/// A lock dropped without [`RetirementLock::release`] (an error return, a panic or a cancelled future) hands its owner
/// record back, the same guarantee the upstream `finally { held.release() }` gives: the file must not stay behind as a
/// live owner's lock that nothing will ever release.
impl Drop for RetirementLock {
    fn drop(&mut self) {
        if !self.released {
            self.released = true;
            release_retirement_lock(&self.lock_path, &self.owner);
        }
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

/// senpi `lock-owner.ts` `LockOwner` + `lockOwnerRecord`: the JSON record a retirement lock file
/// publishes. `token` distinguishes two acquisitions by one process; `pid` + start instant identify
/// the holder across pid reuse (`processStartedAtMs` is the upstream camelCase field).
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RetirementLockOwner {
    #[serde(default)]
    #[allow(dead_code)]
    token: String,
    pid: u32,
    process_started_at_ms: u64,
}

fn lock_owner_record() -> String {
    let (_, process_started_at_ms) =
        crate::schedule::runner_lease::native_identity().unwrap_or((0, 0));
    serde_json::to_string(&RetirementLockOwner {
        token: uuid::Uuid::new_v4().simple().to_string(),
        pid: std::process::id(),
        process_started_at_ms,
    })
    .unwrap_or_else(|_| "{}".to_owned())
}

/// Upstream `parseOwner`: a record without a positive pid and start instant is unreadable.
fn parse_lock_owner(raw: &str) -> Option<RetirementLockOwner> {
    let owner: RetirementLockOwner = serde_json::from_str(raw).ok()?;
    if owner.pid == 0 || owner.process_started_at_ms == 0 {
        return None;
    }
    Some(owner)
}

/// Upstream `ownerGone`: our own pid is gone only when its start instant differs (pid reuse / an
/// earlier generation); another pid is gone when dead, or when the live process started at another
/// instant. A live owner whose start cannot be read keeps the lock (`false`).
async fn retirement_owner_gone(owner: &RetirementLockOwner) -> bool {
    let own_pid = std::process::id();
    if owner.pid == own_pid {
        return match crate::schedule::runner_lease::native_identity() {
            Ok((_, start)) => !crate::schedule::runner_lease::same_process_start(
                owner.process_started_at_ms,
                start,
            ),
            Err(_) => false,
        };
    }
    if !crate::schedule::runner_lease::native_pid_alive(owner.pid) {
        return true;
    }
    let boot = crate::schedule::runner_lease::native_boot_at_ms(false).unwrap_or(0);
    let pid = owner.pid;
    let observed = tokio::task::spawn_blocking(move || {
        crate::schedule::native_probes::read_process_start_ms(pid, boot)
    })
    .await
    .ok()
    .and_then(|result| result.ok())
    .flatten();
    match observed {
        Some(start) => {
            !crate::schedule::runner_lease::same_process_start(owner.process_started_at_ms, start)
        }
        None => false,
    }
}

/// Upstream `predatesBoot`: an ownerless lock is reclaimable only when its mtime is before this boot
/// (nothing from that boot can still hold it). Unprovable boot/mtime keeps the lock.
fn lock_predates_boot(path: &Path) -> bool {
    let Ok(boot) = crate::schedule::runner_lease::native_boot_at_ms(false) else {
        return false;
    };
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    let Ok(mtime) = metadata.modified().and_then(|t| {
        t.duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| io::Error::other("mtime before epoch"))
    }) else {
        return false;
    };
    // senpi BOOT_INSTANT_TOLERANCE_MS; the fork's same-boot tolerance is 120 s (runner_lease `same_boot`).
    u64::try_from(mtime.as_millis())
        .unwrap_or(u64::MAX)
        .saturating_add(120_000)
        < boot
}

/// Publishes `owner` at `path`: private temp file, hard-linked into place (atomic, fails EEXIST on any
/// existing lock file or directory), with an exclusive-create fallback where hard links are missing.
/// `Ok(false)` means a lock is already there.
fn publish_retirement_lock(path: &Path, owner: &str) -> io::Result<bool> {
    let Some(parent) = path.parent() else {
        return Ok(false);
    };
    let temp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("lock"),
        uuid::Uuid::new_v4().simple()
    ));
    let write_temp = || -> io::Result<()> {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(owner.as_bytes())?;
        file.sync_all()
    };
    if let Err(error) = write_temp() {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    match std::fs::hard_link(&temp, path) {
        Ok(()) => {
            let _ = std::fs::remove_file(&temp);
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(&temp);
            Ok(false)
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
            ) =>
        {
            use std::io::Write;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let result = options
                .open(path)
                .and_then(|mut file| file.write_all(owner.as_bytes()));
            let _ = std::fs::remove_file(&temp);
            match result {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
                Err(e) => Err(e),
            }
        }
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            Err(error)
        }
    }
}

/// Directory lock an older build left at the same path. The fork's own legacy directory lock
/// (`lockfile_policy` + `file_lock::HeldFileLock`) writes only a random `owner-token` *inside* the
/// directory, so it has no pid record and is treated as ownerless; an upstream-format
/// `<dir>.owner` sidecar is honored when present (senpi `reclaimDirectory`).
async fn reclaim_retirement_directory(path: &Path) -> io::Result<bool> {
    let sidecar = path.with_file_name(format!(
        "{}.owner",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("lock")
    ));
    let raw = match std::fs::read_to_string(&sidecar) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let gone = match &raw {
        Some(raw) => match parse_lock_owner(raw) {
            Some(owner) => retirement_owner_gone(&owner).await,
            None => lock_predates_boot(path),
        },
        None => lock_predates_boot(path),
    };
    if !gone {
        return Ok(false);
    }
    // Move the record aside first so one contender acts on it; put it back if it changed hands.
    if let Some(raw) = &raw {
        let record_aside = sidecar.with_file_name(format!(
            "{}.{}.{}.reclaim",
            sidecar
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("owner"),
            std::process::id(),
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        match std::fs::rename(&sidecar, &record_aside) {
            Ok(()) => {}
            Err(_) => return Ok(false),
        }
        let moved = std::fs::read_to_string(&record_aside).unwrap_or_default();
        if moved != *raw {
            let _ = std::fs::rename(&record_aside, &sidecar);
            return Ok(false);
        }
        let _ = std::fs::remove_file(&record_aside);
    }
    let dir_aside = path.with_file_name(format!(
        ".{}.{}.reclaim",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("lock"),
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    match std::fs::rename(path, &dir_aside) {
        Ok(()) => match std::fs::symlink_metadata(&dir_aside) {
            Ok(meta) if meta.is_dir() && (raw.is_some() || lock_predates_boot(&dir_aside)) => {
                let _ = std::fs::remove_dir_all(&dir_aside);
                Ok(true)
            }
            Ok(meta) => {
                // A racing contender replaced `path` (e.g. with a fresh file lock) before our
                // rename; restore it without clobbering any newer lock.
                if meta.is_dir() {
                    if !path.exists() {
                        let _ = std::fs::rename(&dir_aside, path);
                    }
                } else if std::fs::hard_link(&dir_aside, path).is_ok() {
                    let _ = std::fs::remove_file(&dir_aside);
                } else if !path.exists() {
                    let _ = std::fs::rename(&dir_aside, path);
                }
                Ok(false)
            }
            Err(_) => Ok(false),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(_) => Ok(false),
    }
}

/// Judges whatever sits at `path` and reclaims it when its owner is provably gone. Returns true when
/// the caller may try to publish again. A missing path is trivially reclaimable.
async fn reclaim_retirement_path(path: &Path) -> io::Result<bool> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    if metadata.is_dir() {
        return reclaim_retirement_directory(path).await;
    }
    let raw = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    let gone = match parse_lock_owner(&raw) {
        Some(owner) => retirement_owner_gone(&owner).await,
        None => lock_predates_boot(path),
    };
    if !gone {
        return Ok(false);
    }
    crate::schedule::runner_lease::break_stale_lock(path, &raw)
        .map(|()| true)
        .map_err(|error| io::Error::other(error.to_string()))
}

/// One take attempt: publish, or reclaim a dead owner and publish once more. `WouldBlock` ("ELOCKED")
/// while a live or unprovable owner holds the path.
async fn take_retirement_lock_once(path: &Path) -> io::Result<String> {
    let owner = lock_owner_record();
    if publish_retirement_lock(path, &owner)? {
        return Ok(owner);
    }
    if reclaim_retirement_path(path).await? && publish_retirement_lock(path, &owner)? {
        return Ok(owner);
    }
    Err(io::Error::new(io::ErrorKind::WouldBlock, "ELOCKED"))
}

/// Upstream `takeRetirementLock`: the ten waits total 10+20+40+80+160+5*250 = 1560 ms; slow identity
/// probes count against the same deadline. Only lock-busy errors retry; anything else throws at once.
async fn take_retirement_lock(path: &Path) -> io::Result<String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1_560);
    let mut attempt = 0u32;
    loop {
        match take_retirement_lock_once(path).await {
            Ok(owner) => return Ok(owner),
            Err(error) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if !crate::lockfile_policy::is_lock_error(&error)
                    || attempt >= 10
                    || remaining.is_zero()
                {
                    return Err(error);
                }
                let backoff = std::cmp::min(
                    std::time::Duration::from_millis(10u64.saturating_mul(1u64 << attempt.min(5))),
                    std::time::Duration::from_millis(250),
                );
                tokio::time::sleep(std::cmp::min(backoff, remaining)).await;
                attempt += 1;
            }
        }
    }
}

/// Upstream `releaseLock`: unlink only while the file still holds this acquisition's record; a lock
/// that changed hands is left to its holder.
fn release_retirement_lock(path: &Path, owner: &str) {
    // Rename aside and verify before unlinking, so a lock that changed hands after our read
    // is put back rather than deleted.
    let _ = crate::schedule::runner_lease::break_stale_lock(path, owner);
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

struct QueuedOpenWaiter {
    key: u64,
    tx: tokio::sync::oneshot::Sender<()>,
    granted: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

type OpenWaiterMap =
    std::collections::HashMap<String, std::collections::VecDeque<QueuedOpenWaiter>>;

/// senpi `HostOpens`: host-local FIFO of opens waiting behind the active opener for one durable id
/// (senpi#9003). The active opener is not queued; waiters hold a oneshot sender. The map entry
/// exists while a turn is active (even with an empty waiter deque) and is removed when the last
/// turn releases. Different ids have independent queues, so unrelated opens never block each other.
#[derive(Default)]
pub struct RetirementOpenQueue {
    waiters: std::sync::Mutex<OpenWaiterMap>,
    next_key: std::sync::atomic::AtomicU64,
}

/// Host context an RPC open passes to [`RetirementAdmission::admit`]: the shared wait queue and
/// the bounded wait (the host's close grace). The fork has no per-open abort signal on the RPC
/// open path; an abandoned waiter is removed by its future's drop guard instead, and the grace
/// timeout bounds a stuck restore.
#[derive(Clone)]
pub struct HostOpens {
    pub queue: std::sync::Arc<RetirementOpenQueue>,
    pub grace: std::time::Duration,
}

impl RetirementOpenQueue {
    /// Wait for this host's turn to open `id`. The first opener for an idle id takes the turn
    /// immediately; a concurrent same-id opener queues FIFO behind it (including a restart
    /// restore). A wait longer than `grace` fails [`RetirementFault::LockUnavailable`] without
    /// stealing the active opener's admission. The returned [`TurnLease`] passes the turn to the
    /// next waiter after the file lock releases.
    async fn acquire_turn(
        self: &std::sync::Arc<Self>,
        id: &str,
        grace: std::time::Duration,
        store: PathBuf,
    ) -> Result<TurnLease, RetirementFault> {
        let (rx, key, granted) = {
            let mut waiters = self
                .waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            use std::collections::hash_map::Entry;
            match waiters.entry(id.to_owned()) {
                Entry::Vacant(entry) => {
                    entry.insert(std::collections::VecDeque::new());
                    return Ok(TurnLease {
                        queue: std::sync::Arc::clone(self),
                        id: id.to_owned(),
                        handed: false,
                    });
                }
                Entry::Occupied(mut entry) => {
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let key = self
                        .next_key
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let granted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    entry.get_mut().push_back(QueuedOpenWaiter {
                        key,
                        tx,
                        granted: std::sync::Arc::clone(&granted),
                    });
                    (rx, key, granted)
                }
            }
        };
        let mut guard = WaiterGuard {
            queue: std::sync::Arc::clone(self),
            id: id.to_owned(),
            key,
            granted,
            disarmed: false,
        };
        match tokio::time::timeout(grace, rx).await {
            Ok(Ok(())) => {
                guard.disarmed = true;
                Ok(TurnLease {
                    queue: std::sync::Arc::clone(self),
                    id: id.to_owned(),
                    handed: false,
                })
            }
            Ok(Err(_)) | Err(_) => {
                guard.cleanup();
                Err(RetirementFault::LockUnavailable { store })
            }
        }
    }

    /// Waits for the open of `id` this host is running, whoever started it, and changes nothing (senpi#9599). Returns
    /// at once when none runs, and also when the open fails or outlasts `grace`: the caller looks at what is loaded.
    pub async fn after_running_open(
        self: &std::sync::Arc<Self>,
        id: &str,
        grace: std::time::Duration,
    ) {
        let running = self
            .waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(id);
        if running {
            drop(self.acquire_turn(id, grace, PathBuf::new()).await);
        }
    }

    /// Pop the front live waiter and hand it the turn; with no live waiters left, drop the id's
    /// entry so the next opener takes the turn directly. Called by the active [`TurnLease`] after
    /// its file lock is released (senpi `leave` / `releaseLock(...).finally(leave)`).
    fn pass_turn(&self, id: &str) {
        let mut waiters = self
            .waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(queue) = waiters.get_mut(id) else {
            return;
        };
        while let Some(waiter) = queue.pop_front() {
            if waiter.tx.send(()).is_ok() {
                waiter
                    .granted
                    .store(true, std::sync::atomic::Ordering::Release);
                return;
            }
        }
        waiters.remove(id);
    }

    #[cfg(test)]
    fn waiter_count(&self, id: &str) -> usize {
        self.waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .map(std::collections::VecDeque::len)
            .unwrap_or(0)
    }

    #[cfg(test)]
    fn entry_present(&self, id: &str) -> bool {
        self.waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(id)
    }
}

/// Active host-local turn for one durable id. Handoff is idempotent; `Drop` is the safety net for
/// every exit path (early error, rollback, forgotten release).
struct TurnLease {
    queue: std::sync::Arc<RetirementOpenQueue>,
    id: String,
    handed: bool,
}

impl TurnLease {
    fn handoff(&mut self) {
        if self.handed {
            return;
        }
        self.handed = true;
        self.queue.pass_turn(&self.id);
    }
}

impl Drop for TurnLease {
    fn drop(&mut self) {
        self.handoff();
    }
}

/// Removes a queued waiter when its wait is abandoned (timeout, closed channel, or dropped
/// future). If `pass_turn` already popped and signaled this waiter (`granted == true`), passes
/// the turn to the next waiter instead of swallowing it.
struct WaiterGuard {
    queue: std::sync::Arc<RetirementOpenQueue>,
    id: String,
    key: u64,
    granted: std::sync::Arc<std::sync::atomic::AtomicBool>,
    disarmed: bool,
}

impl WaiterGuard {
    fn cleanup(&mut self) {
        if self.disarmed {
            return;
        }
        self.disarmed = true;
        self.remove_or_pass();
    }

    fn remove_or_pass(&self) {
        let was_granted = {
            let mut waiters = self
                .queue
                .waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(queue) = waiters.get_mut(&self.id)
                && let Some(pos) = queue.iter().position(|w| w.key == self.key)
            {
                queue.remove(pos);
                false
            } else {
                self.granted.load(std::sync::atomic::Ordering::Acquire)
            }
        };
        if was_granted {
            self.queue.pass_turn(&self.id);
        }
    }
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        self.remove_or_pass();
    }
}

/// Holds the identity across physical admission and consumes its marker only at the successful reply
/// (senpi `admitRetirement`).
pub struct RetirementAdmission {
    lock: Option<RetirementLock>,
    turn: Option<TurnLease>,
    recorded: Option<SessionRetirement>,
    consuming: bool,
}

impl std::fmt::Debug for RetirementAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RetirementAdmission")
            .field("has_lock", &self.lock.is_some())
            .field("has_turn", &self.turn.is_some())
            .field("has_recorded", &self.recorded.is_some())
            .field("consuming", &self.consuming)
            .finish()
    }
}

impl RetirementAdmission {
    /// `explicit` (an `open_session` with `reopenRetired: true`) admits a retired session and consumes the marker
    /// on success; ordinary opens of a retired session are refused `session_retired`.
    pub async fn admit(
        agent_dir: Option<&Path>,
        session_path: Option<&str>,
        durable_session_id: Option<&str>,
        explicit: bool,
        host: Option<HostOpens>,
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
        // senpi#9003: serialize overlapping opens of the same durable id on this host, including a
        // restart restore, before touching the cross-process file lock.
        let turn = match host.as_ref() {
            Some(host) => {
                let store = store_dir(agent_dir);
                Some(host.queue.acquire_turn(&id, host.grace, store).await?)
            }
            None => None,
        };
        let lock = match RetirementLock::acquire(agent_dir.to_path_buf(), id.clone()).await {
            Ok(lock) => lock,
            Err(fault) => {
                drop(turn);
                return Err(fault);
            }
        };
        let recorded = match lock.read() {
            Ok(recorded) => recorded,
            Err(fault) => {
                let _released = lock.release();
                drop(turn);
                return Err(fault);
            }
        };
        let recorded = match (recorded, explicit) {
            (Some(retired), false) => {
                let fault = RetirementFault::Retired(retired);
                let _released = lock.release();
                drop(turn);
                return Err(fault);
            }
            (recorded, _) => recorded,
        };
        Ok(Some(Self {
            lock: Some(lock),
            turn,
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
        // senpi#8969: a successor that lost the lock (opener replacement/reclaim) refuses the admission.
        if let Some(lock) = self.lock.as_ref() {
            lock.assert_held().map_err(|fault| fault.to_string())?;
        }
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
        // Recheck before accepting or consuming a marker (senpi#8969). The assert runs even with no
        // recorded marker; `consuming` flips only after it passes and a marker exists.
        if let Some(lock) = self.lock.as_ref() {
            lock.assert_held()?;
        }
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
        let result = match self.lock.take() {
            Some(lock) => lock.release(),
            None => Ok(()),
        };
        if let Some(mut turn) = self.turn.take() {
            turn.handoff();
        }
        result
    }
}

impl Drop for RetirementAdmission {
    fn drop(&mut self) {
        if let Some(lock) = self.lock.take() {
            let _released = lock.release();
        }
        if let Some(mut turn) = self.turn.take() {
            turn.handoff();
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
            RetirementAdmission::admit(Some(&agent_dir), Some(&path), None, false, None)
                .await
                .err(),
            Some(RetirementFault::Retired(marker.clone()))
        );
        // A failed explicit open rolls the marker back.
        let failed = RetirementAdmission::admit(Some(&agent_dir), Some(&path), None, true, None)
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
        let mut admitted =
            RetirementAdmission::admit(Some(&agent_dir), Some(&path), None, true, None)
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
    async fn a_dropped_lock_hands_its_owner_record_back() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let dropped = RetirementLock::acquire(agent_dir.clone(), "dropped".into())
            .await
            .unwrap();
        drop(dropped);
        let again = RetirementLock::acquire(agent_dir.clone(), "dropped".into())
            .await
            .expect("a dropped lock releases the owner record it published");
        again.release().unwrap();
    }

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

    fn dead_owner() -> String {
        serde_json::json!({
            "pid": std::process::id(),
            "processStartedAtMs": 1,
            "token": "older",
        })
        .to_string()
    }

    #[tokio::test]
    async fn a_killed_opener_s_lock_is_reclaimed_on_the_next_admission() {
        let temp = tempfile::tempdir().unwrap();
        let agent = temp.path();
        let id = "restarted";
        let store = store_dir(agent);
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join(format!("{id}.json.lock")), dead_owner()).unwrap();

        let mut admission = RetirementAdmission::admit(Some(agent), None, Some(id), false, None)
            .await
            .unwrap()
            .expect("durable admission");
        admission.check(Some(id)).unwrap();
        admission.consume().unwrap();
        admission.release().unwrap();

        assert_eq!(std::fs::read_dir(&store).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_requested_marker_survives_a_dead_explicit_open_and_rollback() {
        let temp = tempfile::tempdir().unwrap();
        let agent = temp.path();
        let id = "restarted";
        let path = transcript(agent, id);
        let store = store_dir(agent);
        std::fs::create_dir_all(&store).unwrap();

        let marker = match record_retirement(agent, Some(&path), RetirementReason::Requested)
            .await
            .unwrap()
        {
            RetirementOutcome::Retired(marker) => marker,
            other => panic!("expected retired marker, got {other:?}"),
        };
        std::fs::write(store.join(format!("{id}.json.lock")), dead_owner()).unwrap();

        let refused = RetirementAdmission::admit(Some(agent), None, Some(id), false, None)
            .await
            .unwrap_err();
        assert_eq!(refused.code(), "session_retired");
        assert_eq!(refused.detail(), serde_json::to_value(&marker).unwrap());

        let mut reopening = RetirementAdmission::admit(Some(agent), Some(&path), None, true, None)
            .await
            .unwrap()
            .expect("explicit admission");
        reopening.consume().unwrap();
        assert_eq!(read_session_retirement(agent, id).unwrap(), None);
        reopening.rollback().unwrap();

        assert_eq!(
            read_session_retirement(agent, id).unwrap(),
            Some(marker.clone())
        );
        let takeover = record_retirement(agent, Some(&path), RetirementReason::Takeover)
            .await
            .unwrap();
        match takeover {
            RetirementOutcome::Retired(found) => assert_eq!(found, marker),
            other => panic!("expected retired, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_old_but_live_lock_is_not_reclaimed_and_recovers_after_release() {
        let temp = tempfile::tempdir().unwrap();
        let agent = temp.path();
        let id = "restarted";
        let path = transcript(agent, id);
        let store = store_dir(agent);
        std::fs::create_dir_all(&store).unwrap();

        let held = RetirementAdmission::admit(Some(agent), Some(&path), None, false, None)
            .await
            .unwrap()
            .expect("admission");
        let lock_path = store.join(format!("{id}.json.lock"));
        let old = filetime::FileTime::from_unix_time(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64
                - 60,
            0,
        );
        filetime::set_file_mtime(&lock_path, old).unwrap();

        let err = record_retirement(agent, Some(&path), RetirementReason::Takeover)
            .await
            .unwrap_err();
        match err {
            RetirementWriteError::Fault(fault) => {
                assert_eq!(fault.code(), "retirement_store_unavailable");
                assert_eq!(fault.detail()["action"], "check_retirement_store_and_retry");
            }
            other => panic!("expected typed fault, got {other:?}"),
        }
        held.check(Some(id)).unwrap();
        assert_eq!(read_session_retirement(agent, id).unwrap(), None);
        held.release().unwrap();

        let outcome = record_retirement(agent, Some(&path), RetirementReason::Takeover)
            .await
            .unwrap();
        assert!(
            matches!(outcome, RetirementOutcome::Retired(m) if m.reason == RetirementReason::Takeover)
        );
    }

    #[tokio::test]
    async fn a_legacy_directory_lock_is_reclaimed_only_when_its_owner_is_gone() {
        let temp = tempfile::tempdir().unwrap();
        let agent = temp.path();
        let id = "restarted";
        let store = store_dir(agent);
        std::fs::create_dir_all(&store).unwrap();
        let lock = store.join(format!("{id}.json.lock"));
        let sidecar = store.join(format!("{id}.json.lock.owner"));

        std::fs::create_dir(&lock).unwrap();
        let (_, start) = crate::schedule::runner_lease::native_identity().unwrap();
        std::fs::write(
            &sidecar,
            serde_json::json!({"pid": std::process::id(), "processStartedAtMs": start, "token": "live"})
                .to_string(),
        )
        .unwrap();
        let err = RetirementAdmission::admit(Some(agent), None, Some(id), false, None)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "retirement_store_unavailable");
        assert_eq!(err.detail()["action"], "check_retirement_store_and_retry");

        std::fs::write(&sidecar, dead_owner()).unwrap();
        let admission = RetirementAdmission::admit(Some(agent), None, Some(id), false, None)
            .await
            .unwrap()
            .expect("dead owner reclaimed");
        admission.release().unwrap();

        assert_eq!(std::fs::read_dir(&store).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn an_ownerless_directory_from_this_boot_is_kept() {
        let temp = tempfile::tempdir().unwrap();
        let agent = temp.path();
        let id = "restarted";
        let store = store_dir(agent);
        std::fs::create_dir_all(&store).unwrap();
        let lock = store.join(format!("{id}.json.lock"));
        std::fs::create_dir(&lock).unwrap();

        let err = RetirementAdmission::admit(Some(agent), None, Some(id), false, None)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "retirement_store_unavailable");
        assert_eq!(err.detail()["action"], "check_retirement_store_and_retry");

        let mut names: Vec<String> = std::fs::read_dir(&store)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec![format!("{id}.json.lock")]);
    }

    #[tokio::test]
    async fn two_contenders_for_a_dead_owner_both_keep_the_first_record() {
        let temp = tempfile::tempdir().unwrap();
        let agent = temp.path();
        let id = "restarted";
        let path = transcript(agent, id);
        let store = store_dir(agent);
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join(format!("{id}.json.lock")), dead_owner()).unwrap();

        let (first, second) = tokio::join!(
            record_retirement(agent, Some(&path), RetirementReason::Takeover),
            record_retirement(agent, Some(&path), RetirementReason::Requested),
        );
        let first = match first.unwrap() {
            RetirementOutcome::Retired(m) => m,
            other => panic!("{other:?}"),
        };
        let second = match second.unwrap() {
            RetirementOutcome::Retired(m) => m,
            other => panic!("{other:?}"),
        };
        assert_eq!(first, second);
        assert_eq!(
            read_session_retirement(agent, id).unwrap(),
            Some(first.clone())
        );

        let mut names: Vec<String> = std::fs::read_dir(&store)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec![format!("{id}.json")]);
    }

    #[tokio::test]
    async fn a_lost_lock_refuses_check_consume_and_does_not_release_the_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let agent = temp.path();
        let id = "restarted";
        let path = transcript(agent, id);
        let store = store_dir(agent);
        std::fs::create_dir_all(&store).unwrap();

        let marker = match record_retirement(agent, Some(&path), RetirementReason::Requested)
            .await
            .unwrap()
        {
            RetirementOutcome::Retired(m) => m,
            other => panic!("{other:?}"),
        };
        let mut held = RetirementAdmission::admit(Some(agent), Some(&path), None, true, None)
            .await
            .unwrap()
            .expect("explicit admission");

        let lock_path = store.join(format!("{id}.json.lock"));
        std::fs::rename(&lock_path, store.join(format!("{id}.json.lock.previous"))).unwrap();
        let (_, start) = crate::schedule::runner_lease::native_identity().unwrap();
        let replacement = serde_json::json!({
            "pid": std::process::id(),
            "processStartedAtMs": start,
            "token": "replacement",
        })
        .to_string();
        std::fs::write(&lock_path, &replacement).unwrap();

        let check_err = held.check(Some(id)).unwrap_err();
        assert!(
            check_err.contains("retirement_store_unavailable"),
            "{check_err}"
        );
        assert!(
            check_err.contains("check_retirement_store_and_retry"),
            "{check_err}"
        );

        let consume_err = held.consume().unwrap_err();
        assert_eq!(consume_err.code(), "retirement_store_unavailable");
        assert_eq!(
            consume_err.detail()["action"],
            "check_retirement_store_and_retry"
        );

        held.rollback().unwrap();

        assert_eq!(read_session_retirement(agent, id).unwrap(), Some(marker));
        assert_eq!(std::fs::read_to_string(&lock_path).unwrap(), replacement);
    }

    #[tokio::test]
    async fn direct_lock_clear_refuses_when_lock_was_lost() {
        let temp = tempfile::tempdir().unwrap();
        let agent = temp.path();
        let id = "direct-clear";
        let store = store_dir(agent);
        std::fs::create_dir_all(&store).unwrap();
        let lock = RetirementLock::acquire(agent.to_path_buf(), id.into())
            .await
            .unwrap();
        let marker = lock.record(RetirementReason::Requested).unwrap();
        let lock_path = store.join(format!("{id}.json.lock"));
        let (_, start) = crate::schedule::runner_lease::native_identity().unwrap();
        let replacement = serde_json::json!({
            "pid": std::process::id(),
            "processStartedAtMs": start,
            "token": "stolen",
        })
        .to_string();
        std::fs::write(&lock_path, &replacement).unwrap();

        let err = lock.clear().unwrap_err();
        assert_eq!(err.code(), "retirement_store_unavailable");
        assert_eq!(err.detail()["action"], "check_retirement_store_and_retry");
        assert_eq!(read_session_retirement(agent, id).unwrap(), Some(marker));
        lock.release().unwrap();
        assert_eq!(std::fs::read_to_string(&lock_path).unwrap(), replacement);
    }

    fn host_opens(grace_ms: u64) -> (HostOpens, std::sync::Arc<RetirementOpenQueue>) {
        let queue = std::sync::Arc::new(RetirementOpenQueue::default());
        let host = HostOpens {
            queue: std::sync::Arc::clone(&queue),
            grace: std::time::Duration::from_millis(grace_ms),
        };
        (host, queue)
    }

    async fn open_with_host(
        dir: &Path,
        id: &str,
        explicit: bool,
        host: &HostOpens,
    ) -> Result<Option<RetirementAdmission>, RetirementFault> {
        RetirementAdmission::admit(Some(dir), None, Some(id), explicit, Some(host.clone())).await
    }

    fn poll_once<F: std::future::Future>(fut: std::pin::Pin<&mut F>) -> std::task::Poll<F::Output> {
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        std::future::Future::poll(fut, &mut cx)
    }

    /// senpi#9003: hands off one identity in FIFO order while another identity opens independently.
    #[tokio::test]
    async fn host_queue_hands_off_one_identity_in_order_while_another_opens_independently() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let (host, queue) = host_opens(10_000);
        let id = "restoring";

        let first = open_with_host(dir, id, false, &host)
            .await
            .unwrap()
            .expect("first admission");

        let f2 = open_with_host(dir, id, false, &host);
        tokio::pin!(f2);
        let f3 = open_with_host(dir, id, false, &host);
        tokio::pin!(f3);
        assert!(poll_once(f2.as_mut()).is_pending());
        assert!(poll_once(f3.as_mut()).is_pending());
        assert_eq!(queue.waiter_count(id), 2);

        let other = open_with_host(dir, "independent", false, &host)
            .await
            .unwrap()
            .expect("independent admission");
        other.release().unwrap();

        first.check(Some(id)).unwrap();
        first.release().unwrap();

        // Third waiter stays blocked until the second releases.
        assert!(poll_once(f3.as_mut()).is_pending());

        let second = f2.await.unwrap().expect("second admission");
        second.check(Some(id)).unwrap();
        second.release().unwrap();

        let third = f3.await.unwrap().expect("third admission");
        third.check(Some(id)).unwrap();
        third.release().unwrap();

        assert_eq!(queue.waiter_count(id), 0);
        assert!(!queue.entry_present(id));
        assert!(std::fs::read_dir(store_dir(dir)).unwrap().next().is_none());
    }

    /// senpi#9003: removes an abandoned waiter while the current opener is still active.
    #[tokio::test]
    async fn host_queue_removes_abandoned_waiter_while_active_opener_holds_turn() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let (host, queue) = host_opens(10_000);
        let id = "abandoned-waiter";

        let first = open_with_host(dir, id, false, &host)
            .await
            .unwrap()
            .expect("first admission");
        {
            let abandoned = open_with_host(dir, id, false, &host);
            tokio::pin!(abandoned);
            assert!(poll_once(abandoned.as_mut()).is_pending());
            assert_eq!(queue.waiter_count(id), 1);
        }

        assert_eq!(queue.waiter_count(id), 0);
        assert!(queue.entry_present(id));
        first.check(Some(id)).unwrap();
        first.release().unwrap();

        let next = open_with_host(dir, id, false, &host)
            .await
            .unwrap()
            .expect("reopened after abandon");
        next.check(Some(id)).unwrap();
        next.release().unwrap();
        assert!(!queue.entry_present(id));
    }

    /// senpi#9003: hands off to a later caller when the middle waiter leaves, including after signal.
    #[tokio::test]
    async fn host_queue_hands_off_to_later_caller_when_middle_waiter_leaves() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let (host, queue) = host_opens(10_000);
        let id = "middle-leaves";

        let first = open_with_host(dir, id, false, &host)
            .await
            .unwrap()
            .expect("first admission");
        let mut middle = Box::pin(open_with_host(dir, id, false, &host));
        let last = open_with_host(dir, id, false, &host);
        tokio::pin!(last);
        assert!(poll_once(middle.as_mut()).is_pending());
        assert!(poll_once(last.as_mut()).is_pending());
        assert_eq!(queue.waiter_count(id), 2);

        // Release hands the turn to `middle`; dropping `middle` before it resumes passes the turn to `last`.
        first.release().unwrap();
        drop(middle);

        let next = last.await.unwrap().expect("last waiter admitted");
        next.check(Some(id)).unwrap();
        next.release().unwrap();
        assert!(!queue.entry_present(id));
    }

    /// senpi#9003: bounds the wait without stealing the original admission.
    #[tokio::test]
    async fn host_queue_bounds_wait_without_stealing_original_admission() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let (host, queue) = host_opens(10_000);
        let id = "bounded-wait";

        let first = open_with_host(dir, id, false, &host)
            .await
            .unwrap()
            .expect("first admission");

        let zero_grace = HostOpens {
            queue: std::sync::Arc::clone(&queue),
            grace: std::time::Duration::ZERO,
        };
        let err = open_with_host(dir, id, false, &zero_grace)
            .await
            .unwrap_err();
        assert!(matches!(err, RetirementFault::LockUnavailable { .. }));
        assert_eq!(err.code(), "retirement_store_unavailable");
        assert_eq!(err.detail()["action"], "check_retirement_store_and_retry");

        first.check(Some(id)).unwrap();
        assert_eq!(queue.waiter_count(id), 0);
        assert!(queue.entry_present(id));

        first.release().unwrap();
        assert!(!queue.entry_present(id));
    }

    /// senpi#9599: an attach waits behind the running open and leaves the queue as it found it.
    #[tokio::test]
    async fn waiting_for_a_running_open_ends_with_it_or_with_the_grace() {
        let temp = tempfile::tempdir().unwrap();
        let (host, queue) = host_opens(10_000);
        let id = "loading";
        queue.after_running_open(id, host.grace).await;
        assert!(!queue.entry_present(id));

        let open = open_with_host(temp.path(), id, false, &host)
            .await
            .unwrap()
            .expect("admission");
        queue
            .after_running_open(id, std::time::Duration::ZERO)
            .await;
        assert!(queue.entry_present(id));
        assert_eq!(queue.waiter_count(id), 0);

        let waiting = queue.after_running_open(id, host.grace);
        tokio::pin!(waiting);
        assert!(poll_once(waiting.as_mut()).is_pending());
        assert_eq!(queue.waiter_count(id), 1);
        open.release().unwrap();
        waiting.await;
        assert!(!queue.entry_present(id));
    }

    /// senpi#9003: checks the restored marker after rollback and clears the queue after refusal.
    #[tokio::test]
    async fn host_queue_checks_restored_marker_after_rollback_and_clears_after_refusal() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let id = "rolled-back";
        let marker = {
            let lock = RetirementLock::acquire(dir.to_path_buf(), id.to_owned())
                .await
                .unwrap();
            let rec = lock.record(RetirementReason::Requested).unwrap();
            lock.release().unwrap();
            rec
        };

        let (host, queue) = host_opens(10_000);
        let mut reopening = open_with_host(dir, id, true, &host)
            .await
            .unwrap()
            .expect("explicit reopen");
        reopening.consume().unwrap();

        let refused = open_with_host(dir, id, false, &host);
        tokio::pin!(refused);
        assert!(poll_once(refused.as_mut()).is_pending());
        assert_eq!(queue.waiter_count(id), 1);

        reopening.rollback().unwrap();

        let err = refused.await.unwrap_err();
        assert_eq!(err, RetirementFault::Retired(marker.clone()));
        assert!(!queue.entry_present(id));
        assert_eq!(read_session_retirement(dir, id).unwrap(), Some(marker));

        let mut reopen_again = open_with_host(dir, id, true, &host)
            .await
            .unwrap()
            .expect("second explicit reopen");
        reopen_again.consume().unwrap();
        reopen_again.release().unwrap();
        assert!(!queue.entry_present(id));
        assert_eq!(read_session_retirement(dir, id).unwrap(), None);
    }
}
