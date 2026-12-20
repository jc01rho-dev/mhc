//! Session digest storage (upstream `digest-store.ts`).

use std::{
    collections::{HashMap, hash_map::Entry},
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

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
/// locked.
pub const KEPT_SCAN_DIRS: usize = 8;

/// File inside a scan directory whose exclusive OS lock marks the directory as being written.
const ACTIVE_SCAN_LOCK: &str = "active.lock";

/// Digests stay on this machine under the engine's own state directory
/// (`<stateDir>/onboarding/scans/<scanId>/`, owner-only permissions) and are never sent anywhere.
pub struct FileSessionDigestStore {
    state_dir: PathBuf,
    /// One scan's write holds this store (`execute_onboarding_session_history` creates it per call),
    /// so dropping it releases the locks and finished scans return to ordinary retention.
    active: Mutex<HashMap<String, fs::File>>,
}

pub fn create_session_digest_store(state_dir: impl Into<PathBuf>) -> FileSessionDigestStore {
    FileSessionDigestStore {
        state_dir: state_dir.into(),
        active: Mutex::new(HashMap::new()),
    }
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
        fs::create_dir_all(&directory)?;
        set_mode(&directory, 0o700)?;
        self.lock_scan(scan_id, &directory)?;
        let file = directory.join("digests.jsonl");
        let mut handle = OpenOptions::new().create(true).append(true).open(&file)?;
        handle.write_all(format!("{}\n", digest.to_json_string()).as_bytes())?;
        set_mode(&file, 0o600)?;
        if let Some(scans) = directory.parent() {
            prune_scans(scans, scan_id);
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
        let _ = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(scan_id);
        match fs::remove_dir_all(scan_directory(&self.state_dir, scan_id)?) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

impl FileSessionDigestStore {
    fn lock_scan(&self, scan_id: &str, directory: &Path) -> io::Result<()> {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Entry::Vacant(slot) = active.entry(scan_id.to_owned()) else {
            return Ok(());
        };
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join(ACTIVE_SCAN_LOCK))?;
        match file.try_lock() {
            Ok(()) => {
                slot.insert(file);
            }
            // A second store for the same scan id finds it already protected.
            Err(fs::TryLockError::WouldBlock) => {}
            // A filesystem without advisory locks keeps the previous mtime-only behavior.
            Err(fs::TryLockError::Error(error)) if error.kind() == io::ErrorKind::Unsupported => {}
            Err(fs::TryLockError::Error(error)) => return Err(error),
        }
        Ok(())
    }
}

/// Whether a live store still holds the exclusive OS lock on `directory`'s activity file. The probe
/// drops its own handle on return, so a finished scan's directory stays prunable.
fn scan_is_active(directory: &Path) -> bool {
    let Ok(file) = OpenOptions::new()
        .read(true)
        .write(true)
        .open(directory.join(ACTIVE_SCAN_LOCK))
    else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => false,
        Err(fs::TryLockError::WouldBlock) => true,
        Err(fs::TryLockError::Error(_)) => false,
    }
}

/// Removes the finished scan directories under `scans` beyond the newest [`KEPT_SCAN_DIRS`], ranked
/// by the modification time of their digests file; `current` and directories a running scan still
/// holds locked are always kept. Removal is best effort: a directory that cannot be listed or
/// removed now is retried by the next scan.
fn prune_scans(scans: &Path, current: &str) {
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
        if scan_is_active(&stale) {
            continue;
        }
        // Best effort by design (see above): a failure leaves the directory for the next scan.
        let _ = fs::remove_dir_all(&stale);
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
}
