//! Session retirement (senpi `core/session-retirement.ts`, senpi#7577): a controller can retire a closed session so
//! no host restores it again. The marker lives in `<agentDir>/retired-sessions/<durable-id>.json`, keyed by the
//! transcript header; an absent directory means no retirements. The marker is not a boundary against another process
//! running as the same user: that process can write or remove it.

use crate::file_lock::HeldFileLock;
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
    /// The id is not a session id, so it names no marker and no path is ever built from it (senpi#7622).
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
    /// The typed error data a refusal carries (senpi `errorData`). Files are named RELATIVE to the agent directory
    /// (senpi#7622): an RPC client may run on another machine, so its answer never carries this host's absolute path.
    pub fn detail(&self) -> serde_json::Value {
        match self {
            // senpi's detail is the marker itself (`{ retiredAt, reason }`).
            Self::Retired(retirement) => {
                serde_json::to_value(retirement).unwrap_or_else(|_| serde_json::json!(null))
            }
            Self::MarkerUnavailable { marker } => serde_json::json!({
                "marker": relative_marker_name(marker),
                "action": "repair_retirement_marker",
            }),
            Self::SessionHeaderUnavailable => serde_json::json!({
                "action": "repair_session_header",
            }),
            Self::StoreUnavailable { .. } => serde_json::json!({
                "store": RETIRED_SESSIONS_DIR,
                "action": "repair_retirement_store",
            }),
        }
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
/// host paths (senpi#7622 `describeRetirementFailure`).
pub struct RetirementFailure {
    pub error_data: serde_json::Value,
    pub host_log: String,
}

/// Describes a failed retirement for the two audiences that must never see the same text.
pub fn describe_retirement_failure(fault: &RetirementFault) -> RetirementFailure {
    let mut error_data = fault.detail();
    if let Some(object) = error_data.as_object_mut() {
        object.insert("detail".into(), fault.code().into());
    }
    RetirementFailure {
        error_data,
        host_log: match fault.host_path() {
            Some(path) => format!("{} {} ({})", fault.code(), fault.detail(), path.display()),
            None => format!("{} {}", fault.code(), fault.detail()),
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
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.code())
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
pub fn read_session_retirement(
    agent_dir: &Path,
    id: &str,
) -> Result<Option<SessionRetirement>, RetirementFault> {
    // An id that is not a session id names no marker: only that identity is refused, and no path is ever built from
    // it (senpi#7622), so a path-shaped id never reaches the filesystem.
    if !is_valid_session_id(id) {
        return Err(RetirementFault::SessionHeaderUnavailable);
    }
    read_marker(agent_dir, id)
}

fn read_marker(agent_dir: &Path, id: &str) -> Result<Option<SessionRetirement>, RetirementFault> {
    let store = store_dir(agent_dir);
    match store_health(&store) {
        Ok(()) => {}
        Err(absent_store) if absent_store => return Ok(None),
        Err(_) => {
            return Err(RetirementFault::StoreUnavailable { store });
        }
    }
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

fn sync_path(path: &Path) -> io::Result<()> {
    let file = std::fs::File::open(path)?;
    file.sync_all()
}

/// Serializes retirement and physical open for one durable identity across independent processes (senpi
/// `lockRetirement`): the lock is the marker file itself, taken before any marker write or removal it guards.
pub struct RetirementLock {
    agent_dir: PathBuf,
    id: String,
    held: HeldFileLock,
    guard: crate::lockfile_policy::LockGuard,
}

impl RetirementLock {
    /// Takes `id`'s retirement lock, creating the store (0700, fsynced) when this call did.
    pub async fn acquire(agent_dir: PathBuf, id: String) -> Result<Self, RetirementFault> {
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
        if created {
            let _synced = sync_path(&agent_dir).or_else(|_| sync_path(&store));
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
        let _synced = sync_path(&marker);
        let _synced_store = sync_path(&store);
        Ok(())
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
            Ok(()) => {
                let _synced = sync_path(&store);
                Ok(())
            }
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
            Self::Fault(fault) => formatter.write_str(fault.code()),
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
/// raw error text (senpi#7622).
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
        // senpi#7622: the answer names the marker relative to the agent dir; only the host log carries the path.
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

    /// A transcript whose header id is path-shaped names no marker, so a retirement can never reach outside the store.
    /// senpi#7622: that identity is refused `retirement_marker_unavailable` (repair the header), never read as absent.
    #[test]
    fn a_path_shaped_header_id_names_no_marker() {
        let temp = tempfile::tempdir().unwrap();
        let hostile = temp.path().join("hostile.jsonl");
        std::fs::write(
            &hostile,
            "{\"type\":\"session\",\"version\":3,\"id\":\"../escape\",\"timestamp\":\"1970-01-01T00:00:00.000Z\",\"cwd\":\"/tmp\"}\n",
        )
        .unwrap();
        assert_eq!(session_id_from_file(&hostile.to_string_lossy()), None);
        for id in ["../escape", "a/b", "not a session id"] {
            let fault = read_session_retirement(temp.path(), id).unwrap_err();
            assert_eq!(fault.code(), "retirement_marker_unavailable");
            assert_eq!(
                fault.detail(),
                serde_json::json!({"action": "repair_session_header"})
            );
            assert_eq!(fault.host_path(), None);
        }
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
}
