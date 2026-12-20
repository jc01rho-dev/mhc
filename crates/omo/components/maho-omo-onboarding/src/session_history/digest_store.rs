//! Session digest storage (upstream `digest-store.ts`).

use std::{
    collections::{HashMap, hash_map::Entry},
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use memory_core::locks::{OsLockAttempt, classify_flock_failure};

use super::types::SessionDigest;

pub trait SessionDigestStore: Send + Sync {
    fn put(&self, scan_id: &str, digest: &SessionDigest) -> io::Result<()>;
    fn list(&self, scan_id: &str) -> io::Result<Vec<SessionDigest>>;
    fn drop_scan(&self, scan_id: &str) -> io::Result<()>;
}

fn valid_scan_id(scan_id: &str) -> bool {
    let bytes = scan_id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !scan_id.contains("..")
}

fn invalid_scan_id(scan_id: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "invalid scanId: {}",
            serde_json::Value::String(scan_id.to_owned())
        ),
    )
}

/// `<stateDir>/onboarding/scans/<scanId>`
pub fn scan_directory(state_dir: &Path, scan_id: &str) -> io::Result<PathBuf> {
    if !valid_scan_id(scan_id) {
        return Err(invalid_scan_id(scan_id));
    }
    Ok(state_dir.join("onboarding").join("scans").join(scan_id))
}

/// Digests held only in this process's memory: nothing reaches disk. The onboarding scan uses it, because
/// nothing may be persisted before the user consents; `drop_scan` (or letting the store go) releases them.
#[derive(Default)]
pub struct MemorySessionDigestStore {
    scans: Mutex<HashMap<String, Vec<SessionDigest>>>,
}

pub fn create_memory_session_digest_store() -> MemorySessionDigestStore {
    MemorySessionDigestStore::default()
}

impl SessionDigestStore for MemorySessionDigestStore {
    fn put(&self, scan_id: &str, digest: &SessionDigest) -> io::Result<()> {
        self.scans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(scan_id.to_owned())
            .or_default()
            .push(digest.clone());
        Ok(())
    }
    fn list(&self, scan_id: &str) -> io::Result<Vec<SessionDigest>> {
        Ok(self
            .scans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(scan_id)
            .cloned()
            .unwrap_or_default())
    }
    fn drop_scan(&self, scan_id: &str) -> io::Result<()> {
        self.scans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(scan_id);
        Ok(())
    }
}

/// Most scan directories kept under `<stateDir>/onboarding/scans`, the newest included; older ones
/// are removed when a new scan writes its digests, except directories a running scan still holds
/// locked and, where the filesystem cannot answer a lock probe at all, none of them.
pub const KEPT_SCAN_DIRS: usize = 8;

/// File an earlier build wrote inside a scan directory to mark it as being written; a scan still
/// running from such a build keeps its directory out of retention.
const LEGACY_SCAN_LOCK: &str = "active.lock";

type TryLockFn = dyn Fn(&fs::File) -> Result<(), fs::TryLockError> + Send + Sync;

/// Test seams for the digest store: the non-blocking lock attempt, and the instant a scan directory
/// first exists, so a test can place a retention sweep inside that window.
#[derive(Clone)]
pub struct SessionDigestStoreSeams {
    pub try_lock: Arc<dyn Fn(&fs::File) -> Result<(), fs::TryLockError> + Send + Sync>,
    pub after_directory_created: Arc<dyn Fn(&Path) + Send + Sync>,
}

impl Default for SessionDigestStoreSeams {
    fn default() -> Self {
        Self {
            try_lock: Arc::new(|file: &fs::File| file.try_lock()),
            after_directory_created: Arc::new(|_: &Path| {}),
        }
    }
}

/// One scan's lock, held for as long as the store that writes it lives.
struct HeldScanLock {
    path: PathBuf,
    file: fs::File,
}

/// Digests stay on this machine under the engine's own state directory
/// (`<stateDir>/onboarding/scans/<scanId>/`, owner-only permissions) and are never sent anywhere.
pub struct FileSessionDigestStore {
    state_dir: PathBuf,
    /// One scan's write holds this store (`execute_onboarding_session_history` creates it per call),
    /// so dropping it releases the locks and finished scans return to ordinary retention.
    active: Mutex<HashMap<String, HeldScanLock>>,
    seams: SessionDigestStoreSeams,
}

pub fn create_session_digest_store(state_dir: impl Into<PathBuf>) -> FileSessionDigestStore {
    create_session_digest_store_with_seams(state_dir, SessionDigestStoreSeams::default())
}

pub fn create_session_digest_store_with_seams(
    state_dir: impl Into<PathBuf>,
    seams: SessionDigestStoreSeams,
) -> FileSessionDigestStore {
    FileSessionDigestStore {
        state_dir: state_dir.into(),
        active: Mutex::new(HashMap::new()),
        seams,
    }
}

/// `<stateDir>/onboarding/scan-locks`: a running scan's lock lives beside the scans directory rather
/// than inside it, so no retention sweep can remove the file that proves the scan is running.
fn scan_locks_directory(state_dir: &Path) -> PathBuf {
    state_dir.join("onboarding").join("scan-locks")
}

fn scan_lock_path(locks: &Path, scan_id: &str) -> io::Result<PathBuf> {
    if !valid_scan_id(scan_id) {
        return Err(invalid_scan_id(scan_id));
    }
    Ok(locks.join(format!("{scan_id}.lock")))
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

impl SessionDigestStore for FileSessionDigestStore {
    fn put(&self, scan_id: &str, digest: &SessionDigest) -> io::Result<()> {
        let directory = scan_directory(&self.state_dir, scan_id)?;
        // Before the directory exists: a sweep that runs between these two lines must already see
        // this scan as running, or it would delete a directory that is about to be written.
        self.lock_scan(scan_id)?;
        fs::create_dir_all(&directory)?;
        set_mode(&directory, 0o700)?;
        (self.seams.after_directory_created)(&directory);
        let file = directory.join("digests.jsonl");
        let mut handle = OpenOptions::new().create(true).append(true).open(&file)?;
        handle.write_all(format!("{}\n", digest.to_json_string()).as_bytes())?;
        set_mode(&file, 0o600)?;
        if let Some(scans) = directory.parent() {
            prune_scans(
                scans,
                scan_id,
                &scan_locks_directory(&self.state_dir),
                self.seams.try_lock.as_ref(),
            );
        }
        Ok(())
    }
    fn list(&self, scan_id: &str) -> io::Result<Vec<SessionDigest>> {
        let file = scan_directory(&self.state_dir, scan_id)?.join("digests.jsonl");
        let contents = match fs::read_to_string(&file) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        contents
            .split('\n')
            .filter(|line| !line.is_empty())
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line)
                    .ok()
                    .and_then(|value| SessionDigest::from_json(&value))
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "malformed digest line")
                    })
            })
            .collect()
    }
    fn drop_scan(&self, scan_id: &str) -> io::Result<()> {
        let held = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(scan_id);
        // Still locked while the directory goes: no sweep can be inside it at the same time.
        let result = match fs::remove_dir_all(scan_directory(&self.state_dir, scan_id)?) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
        if let Some(lock) = held {
            remove_held_lock(&lock.path, lock.file);
        }
        result
    }
}

impl Drop for FileSessionDigestStore {
    fn drop(&mut self) {
        let held = self
            .active
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (_, lock) in held.drain() {
            remove_held_lock(&lock.path, lock.file);
        }
    }
}

impl FileSessionDigestStore {
    /// Takes the exclusive lock that marks `scan_id` as running, once per store. Callers take it
    /// before the scan directory exists, so a sweep never sees an unlocked directory being written.
    fn lock_scan(&self, scan_id: &str) -> io::Result<()> {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Entry::Vacant(slot) = active.entry(scan_id.to_owned()) else {
            return Ok(());
        };
        let path = scan_lock_path(&scan_locks_directory(&self.state_dir), scan_id)?;
        if let Some(locks) = path.parent() {
            fs::create_dir_all(locks)?;
            set_mode(locks, 0o700)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        set_mode(&path, 0o600)?;
        match classify_lock((self.seams.try_lock)(&file)) {
            LockAttempt::Acquired => {
                slot.insert(HeldScanLock { path, file });
            }
            // Another store of this process already protects the same scan id.
            LockAttempt::Busy => {}
            // No advisory locks here: the digest is still written, and every sweep on such a
            // filesystem keeps all scan directories because it cannot tell running from finished.
            // The file stays so each later probe keeps answering the same way.
            LockAttempt::Unavailable => {}
            LockAttempt::Failed(error) => return Err(error),
        }
        Ok(())
    }
}

/// What a non-blocking lock attempt on one file says about the scan it stands for.
enum LockAttempt {
    Acquired,
    Busy,
    Unavailable,
    Failed(io::Error),
}

fn classify_lock(attempt: Result<(), fs::TryLockError>) -> LockAttempt {
    match attempt {
        Ok(()) => LockAttempt::Acquired,
        Err(fs::TryLockError::WouldBlock) => LockAttempt::Busy,
        Err(fs::TryLockError::Error(error)) if lock_is_unavailable(&error) => {
            LockAttempt::Unavailable
        }
        Err(fs::TryLockError::Error(error)) => LockAttempt::Failed(error),
    }
}

/// A filesystem that has no advisory locks to give (`ENOLCK`, `EOPNOTSUPP`, `ENOSYS`, or a platform
/// without them at all) can never answer a probe, so it must not authorize a deletion.
fn lock_is_unavailable(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Unsupported
        || error.raw_os_error().is_some_and(|errno| {
            matches!(
                classify_flock_failure(errno),
                OsLockAttempt::Unavailable { .. }
            )
        })
}

/// What a probe of one lock file found.
enum ScanLockProbe {
    /// Nothing holds the lock; a lock the probe itself took is released on drop.
    Idle(Option<fs::File>),
    Running,
    /// The probe could not tell, so the scan must be treated as running.
    Unknown,
}

fn probe_lock(path: &Path, try_lock: &TryLockFn) -> ScanLockProbe {
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return ScanLockProbe::Idle(None),
        // An unreadable lock file says nothing about the scan behind it.
        Err(_) => return ScanLockProbe::Unknown,
    };
    match classify_lock(try_lock(&file)) {
        LockAttempt::Acquired => ScanLockProbe::Idle(Some(file)),
        LockAttempt::Busy => ScanLockProbe::Running,
        LockAttempt::Unavailable | LockAttempt::Failed(_) => ScanLockProbe::Unknown,
    }
}

/// Whether a scan still writes into `directory`: its own lock first, then the one an earlier build
/// wrote inside the directory. The returned lock, when present, stays held so the caller can remove
/// the directory without a sweep of its own racing in.
fn scan_activity(directory: &Path, lock_path: &Path, try_lock: &TryLockFn) -> ScanLockProbe {
    let held = probe_lock(lock_path, try_lock);
    if !matches!(held, ScanLockProbe::Idle(_)) {
        return held;
    }
    match probe_lock(&directory.join(LEGACY_SCAN_LOCK), try_lock) {
        ScanLockProbe::Idle(_) => held,
        ScanLockProbe::Running => ScanLockProbe::Running,
        ScanLockProbe::Unknown => ScanLockProbe::Unknown,
    }
}

/// Removes a held lock file so the lock directory does not accumulate one per scan forever. Unix
/// unlinks while the lock is still held, leaving the lock on an inode nobody can open again, and the
/// handle is released by returning; Windows only allows the unlink once the handle is closed, so it
/// is retried then.
fn remove_held_lock(path: &Path, held: fs::File) {
    if fs::remove_file(path).is_ok() {
        return;
    }
    drop(held);
    let _ = fs::remove_file(path);
}

/// Removes the finished scan directories under `scans` beyond the newest [`KEPT_SCAN_DIRS`], ranked
/// by the modification time of their digests file. `current` is always kept, and so is any directory
/// whose scan lock is held or cannot be probed; only a directory proven idle is removed, together
/// with its lock file. Removal is best effort: a directory that cannot be listed or removed now is
/// retried by the next scan.
fn prune_scans(scans: &Path, current: &str, locks: &Path, try_lock: &TryLockFn) {
    let Ok(entries) = fs::read_dir(scans) else {
        return;
    };
    let mut others: Vec<(SystemTime, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy() != current)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| {
            let path = entry.path();
            let modified = fs::metadata(path.join("digests.jsonl"))
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (modified, path)
        })
        .collect();
    others.sort_by(|a, b| b.cmp(a));
    for (_, stale) in others.into_iter().skip(KEPT_SCAN_DIRS.saturating_sub(1)) {
        let Some(name) = stale.file_name() else {
            continue;
        };
        let lock_path = locks.join(format!("{}.lock", name.to_string_lossy()));
        let ScanLockProbe::Idle(held) = scan_activity(&stale, &lock_path, try_lock) else {
            continue;
        };
        // Best effort by design (see above): a failure leaves the directory for the next scan.
        let _ = fs::remove_dir_all(&stale);
        if let Some(held) = held {
            remove_held_lock(&lock_path, held);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_history::types::AgentSessionSource;

    fn digest(key: &str) -> SessionDigest {
        SessionDigest {
            session_key: key.into(),
            source: AgentSessionSource::Codex,
            provider_session_id: "p".into(),
            cwd: "/c".into(),
            title: "t".into(),
            model: None,
            started_at: "a".into(),
            last_active_at: "b".into(),
            message_count: 1,
            first_request: "r".into(),
            tools_used: vec![],
            files_changed: vec![],
            outcome: "o".into(),
            truncated: false,
        }
    }

    #[test]
    fn rejects_unsafe_scan_ids() {
        for bad in ["", "..", "a/b", "a..b", ".hidden", "a b"] {
            let error = scan_directory(Path::new("/s"), bad)
                .err()
                .map(|e| e.to_string());
            assert!(
                error.is_some_and(|m| m.starts_with("invalid scanId: ")),
                "{bad}"
            );
        }
        assert!(scan_directory(Path::new("/s"), "tui-1.2_x").is_ok());
    }

    #[test]
    fn file_store_round_trips_and_drops() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let store = create_session_digest_store(dir.path());
        assert!(store.list("scan1")?.is_empty());
        store.put("scan1", &digest("k1"))?;
        store.put("scan1", &digest("k2"))?;
        let listed = store.list("scan1")?;
        assert_eq!(
            listed
                .iter()
                .map(|d| d.session_key.as_str())
                .collect::<Vec<_>>(),
            vec!["k1", "k2"]
        );
        assert!(
            dir.path()
                .join("onboarding/scans/scan1/digests.jsonl")
                .exists()
        );
        store.drop_scan("scan1")?;
        assert!(store.list("scan1")?.is_empty());
        Ok(())
    }

    #[test]
    fn memory_store_never_touches_disk() -> Result<(), Box<dyn std::error::Error>> {
        let store = create_memory_session_digest_store();
        store.put("s", &digest("k"))?;
        assert_eq!(store.list("s")?.len(), 1);
        store.drop_scan("s")?;
        assert!(store.list("s")?.is_empty());
        Ok(())
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn digest_files_are_private_and_old_scan_dirs_are_removed()
    -> Result<(), Box<dyn std::error::Error>> {
        let state = tempfile::tempdir()?;
        let base = SystemTime::now() - std::time::Duration::from_secs(3_600);
        // given more scans than are kept, each older than the next, each from its own store as the
        // tool creates one per scan
        let total = KEPT_SCAN_DIRS + 3;
        for index in 0..total {
            let scan_id = format!("scan-{index:02}");
            let store = create_session_digest_store(state.path());
            store.put(&scan_id, &digest("k"))?;
            let file = scan_directory(state.path(), &scan_id)?.join("digests.jsonl");
            std::fs::File::options()
                .write(true)
                .open(&file)?
                .set_modified(base + std::time::Duration::from_secs(index as u64))?;
        }
        // then only the newest scan directories remain, the latest included
        let kept = entries(&state.path().join("onboarding/scans"));
        let expected: Vec<String> = (total - KEPT_SCAN_DIRS..total)
            .map(|index| format!("scan-{index:02}"))
            .collect();
        assert_eq!(kept, expected);
        // and the digests file is readable by its owner only
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let latest = scan_directory(state.path(), &format!("scan-{:02}", total - 1))?
                .join("digests.jsonl");
            let mode = std::fs::metadata(latest)?.permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        Ok(())
    }

    #[test]
    fn a_running_scans_directory_survives_retention_pruning()
    -> Result<(), Box<dyn std::error::Error>> {
        let state = tempfile::tempdir()?;
        let base = SystemTime::now() - std::time::Duration::from_secs(3_600);
        // given a scan still running whose digests are older than every completed scan
        let running = create_session_digest_store(state.path());
        running.put("live-scan", &digest("live"))?;
        let live_digests = scan_directory(state.path(), "live-scan")?.join("digests.jsonl");
        std::fs::File::options()
            .write(true)
            .open(&live_digests)?
            .set_modified(base)?;
        // and more completed scans than are kept, each newer than the last
        let total = KEPT_SCAN_DIRS + 2;
        for index in 0..total {
            let scan_id = format!("scan-{index:02}");
            let store = create_session_digest_store(state.path());
            store.put(&scan_id, &digest("k"))?;
            let file = scan_directory(state.path(), &scan_id)?.join("digests.jsonl");
            std::fs::File::options()
                .write(true)
                .open(&file)?
                .set_modified(base + std::time::Duration::from_secs(index as u64 + 1))?;
        }
        // then the running scan keeps its directory and digest while only the newest completed
        // scans remain
        assert_eq!(running.list("live-scan")?.len(), 1);
        let mut expected: Vec<String> = vec!["live-scan".into()];
        expected.extend((total - KEPT_SCAN_DIRS..total).map(|index| format!("scan-{index:02}")));
        expected.sort();
        assert_eq!(entries(&state.path().join("onboarding/scans")), expected);
        // and once the scan's store drops, its directory returns to ordinary retention
        drop(running);
        let later = create_session_digest_store(state.path());
        later.put("scan-after", &digest("k"))?;
        let mut expected = (total - KEPT_SCAN_DIRS + 1..total)
            .map(|index| format!("scan-{index:02}"))
            .collect::<Vec<_>>();
        expected.push("scan-after".into());
        expected.sort();
        assert_eq!(entries(&state.path().join("onboarding/scans")), expected);
        Ok(())
    }

    #[test]
    fn a_scan_is_locked_before_its_directory_is_written() -> Result<(), Box<dyn std::error::Error>>
    {
        let state = tempfile::tempdir()?;
        let base = SystemTime::now() - std::time::Duration::from_secs(3_600);
        // given as many finished scans as retention keeps beside a current one, every one newer than
        // the scan about to start
        for index in 0..(KEPT_SCAN_DIRS - 1) {
            let scan_id = format!("scan-{index:02}");
            let store = create_session_digest_store(state.path());
            store.put(&scan_id, &digest("k"))?;
            let file = scan_directory(state.path(), &scan_id)?.join("digests.jsonl");
            std::fs::File::options()
                .write(true)
                .open(&file)?
                .set_modified(base + std::time::Duration::from_secs(index as u64 + 1))?;
        }
        // when another scan's sweep runs in the window where this scan's directory exists but its
        // first digest does not, so nothing yet ranks it ahead of the finished scans
        let observed = Arc::new(Mutex::new(None::<(bool, bool, Option<io::Error>)>));
        let state_dir = state.path().to_path_buf();
        let sweeper: Arc<dyn Fn(&Path) + Send + Sync> = {
            let observed = Arc::clone(&observed);
            Arc::new(move |_directory: &Path| {
                let lock_path = state_dir.join("onboarding/scan-locks/live-scan.lock");
                let held = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&lock_path)
                    .is_ok_and(|file| matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock)));
                let sweep = create_session_digest_store(state_dir.clone())
                    .put("scan-other", &digest("other"))
                    .err();
                let live_dir = state_dir.join("onboarding/scans/live-scan").is_dir();
                *observed
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some((held, live_dir, sweep));
            })
        };
        let store = create_session_digest_store_with_seams(
            state.path(),
            SessionDigestStoreSeams {
                after_directory_created: sweeper,
                ..Default::default()
            },
        );
        store.put("live-scan", &digest("live"))?;
        // then this scan was already marked running when its directory first existed, and the sweep
        // left both the directory and the digest it went on to write
        let (held, live_dir, sweep) = observed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or("the sweep did not run")?;
        assert!(
            held,
            "the scan must hold its lock before its directory exists"
        );
        assert!(live_dir, "the sweep removed the running scan's directory");
        assert!(sweep.is_none(), "the sweep failed: {sweep:?}");
        assert_eq!(store.list("live-scan")?.len(), 1);
        let mut expected: Vec<String> = (1..(KEPT_SCAN_DIRS - 1))
            .map(|index| format!("scan-{index:02}"))
            .collect();
        expected.push("live-scan".into());
        expected.push("scan-other".into());
        expected.sort();
        assert_eq!(entries(&state.path().join("onboarding/scans")), expected);
        Ok(())
    }

    #[test]
    fn a_scan_from_an_earlier_build_keeps_its_directory() -> Result<(), Box<dyn std::error::Error>>
    {
        let state = tempfile::tempdir()?;
        let base = SystemTime::now() - std::time::Duration::from_secs(3_600);
        // given a scan still running from a build that locked the file inside its directory
        let legacy = scan_directory(state.path(), "legacy-scan")?;
        fs::create_dir_all(&legacy)?;
        let legacy_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(legacy.join("active.lock"))?;
        legacy_lock.try_lock().map_err(|_| "legacy lock")?;
        fs::write(legacy.join("digests.jsonl"), "")?;
        fs::File::options()
            .write(true)
            .open(legacy.join("digests.jsonl"))?
            .set_modified(base)?;
        // and more scans than are kept have finished since
        let total = KEPT_SCAN_DIRS + 1;
        for index in 0..total {
            let scan_id = format!("scan-{index:02}");
            create_session_digest_store(state.path()).put(&scan_id, &digest("k"))?;
            let file = scan_directory(state.path(), &scan_id)?.join("digests.jsonl");
            fs::File::options()
                .write(true)
                .open(&file)?
                .set_modified(base + std::time::Duration::from_secs(index as u64 + 1))?;
        }
        // then the older build's running scan kept its directory
        assert!(legacy.join("digests.jsonl").exists());
        Ok(())
    }

    #[test]
    fn finished_scans_leave_no_lock_files_behind() -> Result<(), Box<dyn std::error::Error>> {
        let state = tempfile::tempdir()?;
        let base = SystemTime::now() - std::time::Duration::from_secs(3_600);
        let locks = state.path().join("onboarding/scan-locks");
        // given a finished scan whose released lock file a crash left behind
        let released = create_session_digest_store(state.path());
        released.put("scan-00", &digest("k"))?;
        drop(released);
        fs::write(locks.join("scan-00.lock"), "")?;
        let old = scan_directory(state.path(), "scan-00")?.join("digests.jsonl");
        fs::File::options()
            .write(true)
            .open(&old)?
            .set_modified(base)?;
        // and more finished scans than are kept, each newer than the last
        let total = KEPT_SCAN_DIRS + 1;
        for index in 1..=total {
            let scan_id = format!("scan-{index:02}");
            let store = create_session_digest_store(state.path());
            store.put(&scan_id, &digest("k"))?;
            let file = scan_directory(state.path(), &scan_id)?.join("digests.jsonl");
            fs::File::options()
                .write(true)
                .open(&file)?
                .set_modified(base + std::time::Duration::from_secs(index as u64))?;
        }
        // then the pruned scan took its leftover lock file along, and every dropped store already
        // removed its own
        assert!(entries(&locks).is_empty(), "{:?}", entries(&locks));
        let kept: Vec<String> = (2..=total)
            .map(|index| format!("scan-{index:02}"))
            .collect();
        assert_eq!(entries(&state.path().join("onboarding/scans")), kept);
        Ok(())
    }

    #[test]
    fn a_filesystem_without_advisory_locks_keeps_every_scan_directory()
    -> Result<(), Box<dyn std::error::Error>> {
        let state = tempfile::tempdir()?;
        // given a filesystem whose every lock attempt reports that it cannot lock at all
        let seams = SessionDigestStoreSeams {
            try_lock: Arc::new(|_: &fs::File| -> Result<(), fs::TryLockError> {
                Err(fs::TryLockError::Error(io::Error::from(
                    io::ErrorKind::Unsupported,
                )))
            }),
            ..Default::default()
        };
        let base = SystemTime::now() - std::time::Duration::from_secs(3_600);
        // when more scans than are kept finish
        let total = KEPT_SCAN_DIRS + 3;
        for index in 0..total {
            let scan_id = format!("scan-{index:02}");
            create_session_digest_store_with_seams(state.path(), seams.clone())
                .put(&scan_id, &digest("k"))?;
            let file = scan_directory(state.path(), &scan_id)?.join("digests.jsonl");
            std::fs::File::options()
                .write(true)
                .open(&file)?
                .set_modified(base + std::time::Duration::from_secs(index as u64))?;
        }
        // then none is removed, because no probe can prove that a scan has finished
        let expected: Vec<String> = (0..total).map(|index| format!("scan-{index:02}")).collect();
        assert_eq!(entries(&state.path().join("onboarding/scans")), expected);
        Ok(())
    }
}
