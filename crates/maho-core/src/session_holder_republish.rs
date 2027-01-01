//! Put-back for this process's session holder record: senpi `packages/coding-agent/src/core/session-holder-republish.ts`
//! (omo#16533, senpi#8510/#8520). Ports the final upstream state of `dd9c9c96b2`.
//!
//! A record is published once when a session is opened, but another process can remove it while this one still
//! holds the session (a second host that opened the same session unloads it and takes the emptied directory with
//! it). Nothing else would ever publish it again, so every proof of who holds the session fails until this process
//! exits. Each held record is watched and published again once it is gone.
//!
//! Upstream watches with `fs.watch`. `maho-core` has no `notify` dependency and avoids raw inotify
//! FFI under `unsafe_code = "deny"`, so the watch uses a single shared background thread
//! (`file_lock.rs` heartbeat style) that polls registered paths on a backup cadence and runs the
//! same debounced put-back.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::session_write_fence::read_session_fence;

/// A put-back waits out the removal that triggered it: a session directory being deleted reports its holder record
/// gone before the delete is done, and writing it back then would fail the delete (ENOTEMPTY) and revive the session.
const PUT_BACK_DELAY_MS: u64 = 250;
/// Backup poll of the shared std-thread watch: std has no directory events without `notify`, so the watch thread
/// compares each watched directory's state on this cadence and debounces for [`PUT_BACK_DELAY_MS`] before putting back.
const WATCH_POLL_MS: u64 = 100;

#[derive(Clone, Debug)]
struct HeldRecord {
    generation: u64,
    holder_dir: PathBuf,
    identity: String,
    session_file: String,
    /// The session file's write-fence token when the record was published; `None` if the initial
    /// fence read failed so the next repair treats the session as taken over (senpi#3652).
    fence: Option<String>,
}

fn held_records() -> &'static Mutex<HashMap<PathBuf, HeldRecord>> {
    static RECORDS: OnceLock<Mutex<HashMap<PathBuf, HeldRecord>>> = OnceLock::new();
    RECORDS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_hold_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::SeqCst)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WatchKind {
    /// The holder's own directory: a registered record disappearing wakes the put-back.
    HolderDir,
    /// The session's directory: a removal of the whole `session-holders` tree takes the holder directory's watch
    /// with it.
    SessionDir,
}

struct WatchEntry {
    kind: WatchKind,
    records: HashSet<PathBuf>,
    last_missing: HashSet<PathBuf>,
    last_holders_present: bool,
}

#[derive(Default)]
struct WatcherState {
    watches: HashMap<PathBuf, WatchEntry>,
    /// Earliest instant at which a debounced `republish_now` should run.
    republish_at: Option<Instant>,
    thread_started: bool,
}

/// Global lock hierarchy: `holder_records` (`runner_lease`) -> `held_records` -> `watcher_sync`.
fn watcher_sync() -> &'static (Mutex<WatcherState>, Condvar) {
    static SYNC: OnceLock<(Mutex<WatcherState>, Condvar)> = OnceLock::new();
    SYNC.get_or_init(|| (Mutex::new(WatcherState::default()), Condvar::new()))
}

fn lock_or_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn same_hold(record: &Path, generation: u64) -> bool {
    lock_or_recover(held_records())
        .get(record)
        .is_some_and(|current| current.generation == generation)
}

fn read_if_present(path: &Path) -> std::io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Creates `path` when missing; `false` when its parent is gone. Never creates the parent.
fn ensure_dir(path: &Path) -> std::io::Result<bool> {
    match std::fs::create_dir(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether a takeover advanced the session's write fence since this hold published its record.
fn revoked(held: &HeldRecord) -> std::io::Result<bool> {
    let Some(expected) = held.fence.as_deref() else {
        return Ok(true);
    };
    Ok(read_session_fence(&held.session_file)? != expected)
}

fn temp_record_path(record: &Path) -> PathBuf {
    let mut name = record.as_os_str().to_owned();
    let token = uuid::Uuid::new_v4().to_string();
    name.push(format!(".{}.tmp", &token[..8]));
    PathBuf::from(name)
}

/// Writes `record` back. The holder directories are created again when the whole `session-holders` tree went, one
/// level at a time and never the session's own directory: a session whose directory was removed is gone, never this
/// process's to bring back.
fn put_back(record: &Path, held: &HeldRecord) -> std::io::Result<bool> {
    let Some(holders_root) = held.holder_dir.parent() else {
        return Ok(false);
    };
    if !ensure_dir(holders_root)? || !ensure_dir(&held.holder_dir)? {
        return Ok(false);
    }
    let temp = temp_record_path(record);
    std::fs::write(&temp, held.identity.as_bytes())?;
    #[cfg(test)]
    {
        if let Some(hook) = test_support::take_before_rename() {
            hook(record, &temp);
        }
    }
    // Hold `held_records` across the generation check and rename so a concurrent release or
    // re-acquisition cannot race between the check and the rename: a released or superseded hold
    // drops its temp file and never resurrects or overwrites `record`.
    let rename_result = {
        let records = lock_or_recover(held_records());
        if records
            .get(record)
            .is_none_or(|current| current.generation != held.generation)
        {
            None
        } else {
            Some(std::fs::rename(&temp, record))
        }
    };
    match rename_result {
        None => {
            let _ = std::fs::remove_file(&temp);
            return Ok(false);
        }
        Some(Err(error)) => {
            let _ = std::fs::remove_file(&temp);
            return Err(error);
        }
        Some(Ok(())) => {}
    }
    // Revoked while this write was in flight (review of senpi#8520): a takeover that advanced the fence after the
    // check in `repair_one` may already have finished, so the rename above resurrected a record it removed. A
    // takeover advances the fence before it removes a record (`live_holders`), so a fence still unchanged here means
    // any takeover's removal comes after this rename and takes the record with it; a moved fence withdraws it.
    if revoked(held)? {
        if stop_keeping_holder_record_if_generation(record, held.generation) {
            match std::fs::remove_file(record) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        return Ok(false);
    }
    Ok(true)
}

/// Puts `record` back when it is missing; `Ok(true)` when it was restored. A record removed by a takeover is not
/// lost but revoked: `live_holders` advances the session's write fence before it removes a holder it judged gone
/// (senpi#3658). A holder whose fence token changed since it published stops guarding the record for good, so a
/// frozen process that resumes never reclaims a session another generation took over.
fn repair_one(record: &Path, held: &HeldRecord) -> std::io::Result<bool> {
    if let Some(content) = read_if_present(record)? {
        if content != held.identity {
            stop_keeping_holder_record_if_generation(record, held.generation);
        }
        return Ok(false);
    }
    if revoked(held)? {
        stop_keeping_holder_record_if_generation(record, held.generation);
        return Ok(false);
    }
    if !same_hold(record, held.generation) || !put_back(record, held)? {
        return Ok(false);
    }
    watch_path_for_hold(
        &held.holder_dir,
        record,
        held.generation,
        WatchKind::HolderDir,
    );
    Ok(true)
}

fn resync_restored_watches(restored: &[PathBuf]) {
    if restored.is_empty() {
        return;
    }
    let restored_set: HashSet<&PathBuf> = restored.iter().collect();
    let (mutex, _) = watcher_sync();
    let mut state = lock_or_recover(mutex);
    for entry in state.watches.values_mut() {
        match entry.kind {
            WatchKind::HolderDir => {
                entry
                    .last_missing
                    .retain(|record| !restored_set.contains(record));
            }
            WatchKind::SessionDir => {
                if entry
                    .records
                    .iter()
                    .any(|record| restored_set.contains(record))
                {
                    entry.last_holders_present = true;
                }
            }
        }
    }
}

fn republish_now() -> Vec<PathBuf> {
    let snapshot = lock_or_recover(held_records()).clone();
    let mut restored = Vec::new();
    for (record, held) in snapshot {
        // One record that cannot be read or written back (a full disk, a file where its directory was) must neither
        // stop the others from being restored nor escape into the holding process.
        match repair_one(&record, &held) {
            Ok(true) => restored.push(record),
            Ok(false) => {}
            Err(cause) => eprintln!(
                "session holder record {} could not be put back: {cause}",
                record.display()
            ),
        }
    }
    resync_restored_watches(&restored);
    #[cfg(test)]
    test_support::notify(&restored);
    restored
}

/// Re-publishes every record this process still holds that is missing from disk; returns how many it restored. A
/// record another writer replaced is no longer this hold's to guard: only one that disappeared is put back.
pub async fn republish_lost_holder_records() -> usize {
    republish_now().len()
}

/// Watches `path` for `record` while `generation` is still active; a watch whose directory was removed is dropped
/// and taken again at the next put-back.
fn watch_path_for_hold(path: &Path, record: &Path, generation: u64, kind: WatchKind) -> bool {
    let records = lock_or_recover(held_records());
    if records
        .get(record)
        .is_none_or(|current| current.generation != generation)
    {
        return false;
    }
    let (mutex, condvar) = watcher_sync();
    let mut state = lock_or_recover(mutex);
    if let Some(entry) = state.watches.get_mut(path) {
        entry.records.insert(record.to_owned());
        entry.last_missing.remove(record);
        if entry.kind == WatchKind::SessionDir {
            entry.last_holders_present = path.join("session-holders").is_dir();
        }
        return true;
    }
    if !path.is_dir() {
        return false;
    }
    if !state.thread_started {
        if std::thread::Builder::new()
            .name("session-holder-watch".to_owned())
            .spawn(watcher_loop)
            .is_err()
        {
            return false;
        }
        state.thread_started = true;
    }
    state.watches.insert(
        path.to_owned(),
        WatchEntry {
            kind,
            records: HashSet::from([record.to_owned()]),
            last_missing: HashSet::new(),
            last_holders_present: true,
        },
    );
    condvar.notify_one();
    true
}

struct WatchSnapshot {
    path: PathBuf,
    kind: WatchKind,
    records: HashSet<PathBuf>,
    last_missing: HashSet<PathBuf>,
    last_holders_present: bool,
}

struct WatchUpdate {
    path: PathBuf,
    last_missing: HashSet<PathBuf>,
    last_holders_present: bool,
}

fn watcher_loop() {
    let poll = Duration::from_millis(WATCH_POLL_MS);
    let delay = Duration::from_millis(PUT_BACK_DELAY_MS);
    let (mutex, condvar) = watcher_sync();
    loop {
        let (snapshot, due_republish) = {
            let mut state = lock_or_recover(mutex);
            while state.watches.is_empty() && state.republish_at.is_none() {
                state = condvar
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            #[cfg(test)]
            let paused = test_support::paused();
            #[cfg(not(test))]
            let paused = false;
            let wait = if paused {
                poll
            } else {
                match state.republish_at {
                    Some(deadline) => deadline.saturating_duration_since(Instant::now()).min(poll),
                    None => poll,
                }
            };
            if !wait.is_zero() {
                let (guard, _) = condvar
                    .wait_timeout(state, wait)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state = guard;
            }
            #[cfg(test)]
            if test_support::paused() {
                continue;
            }
            let now = Instant::now();
            let due = state.republish_at.is_some_and(|deadline| now >= deadline);
            if due {
                state.republish_at = None;
            }
            let snapshot: Vec<WatchSnapshot> = state
                .watches
                .iter()
                .map(|(path, entry)| WatchSnapshot {
                    path: path.clone(),
                    kind: entry.kind,
                    records: entry.records.clone(),
                    last_missing: entry.last_missing.clone(),
                    last_holders_present: entry.last_holders_present,
                })
                .collect();
            (snapshot, due)
        };
        if due_republish {
            republish_now();
            continue;
        }

        let mut retired: Vec<PathBuf> = Vec::new();
        let mut updates: Vec<WatchUpdate> = Vec::new();
        let mut trigger = false;
        for WatchSnapshot {
            path,
            kind,
            records,
            last_missing,
            last_holders_present,
        } in snapshot
        {
            match kind {
                WatchKind::HolderDir => {
                    if !path.is_dir() {
                        retired.push(path);
                        trigger = true;
                    } else {
                        let current: HashSet<PathBuf> = records
                            .into_iter()
                            .filter(|record| record.try_exists().is_ok_and(|exists| !exists))
                            .collect();
                        // Trigger only on newly missing records, never when a restored record reappears.
                        if current.iter().any(|record| !last_missing.contains(record)) {
                            trigger = true;
                        }
                        if current != last_missing {
                            updates.push(WatchUpdate {
                                path,
                                last_missing: current,
                                last_holders_present,
                            });
                        }
                    }
                }
                WatchKind::SessionDir => {
                    if !path.is_dir() {
                        // Always retire a vanished session directory even when `session-holders`
                        // was already absent (`last_holders_present == false`).
                        retired.push(path);
                        if last_holders_present {
                            trigger = true;
                        }
                    } else {
                        let present = path.join("session-holders").is_dir();
                        if last_holders_present && !present {
                            trigger = true;
                        }
                        if present != last_holders_present {
                            updates.push(WatchUpdate {
                                path,
                                last_missing,
                                last_holders_present: present,
                            });
                        }
                    }
                }
            }
        }

        if !retired.is_empty() || !updates.is_empty() || trigger {
            #[cfg(test)]
            let retired_notify = retired.clone();
            {
                let mut state = lock_or_recover(mutex);
                for path in retired {
                    state.watches.remove(&path);
                }
                for update in updates {
                    if let Some(entry) = state.watches.get_mut(&update.path) {
                        entry.last_missing = update.last_missing;
                        entry.last_holders_present = update.last_holders_present;
                    }
                }
                if trigger && state.republish_at.is_none() {
                    state.republish_at = Some(Instant::now() + delay);
                }
            }
            #[cfg(test)]
            test_support::notify_retired(&retired_notify);
        }
    }
}

/// Keeps `record` published while this process holds `session_file`, with `identity` as its content.
pub fn keep_holder_record_published(record: &Path, identity: &str, session_file: &str) {
    let Some(holder_dir) = record.parent().map(Path::to_owned) else {
        return;
    };
    // A fence the read cannot take is stored as `None`: the next repair then treats the session as taken over.
    let fence = read_session_fence(session_file).ok();
    let generation = next_hold_generation();
    lock_or_recover(held_records()).insert(
        record.to_owned(),
        HeldRecord {
            generation,
            holder_dir: holder_dir.clone(),
            identity: identity.to_owned(),
            session_file: session_file.to_owned(),
            fence,
        },
    );
    watch_path_for_hold(&holder_dir, record, generation, WatchKind::HolderDir);
    // A removal of the whole `session-holders` tree takes the holder directory's own watch with it.
    if let Some(session_dir) = holder_dir.parent().and_then(Path::parent) {
        watch_path_for_hold(session_dir, record, generation, WatchKind::SessionDir);
    }
}

fn remove_watches_for_record(record: &Path) {
    let (mutex, condvar) = watcher_sync();
    let mut state = lock_or_recover(mutex);
    state.watches.retain(|_, entry| {
        entry.records.remove(record);
        !entry.records.is_empty()
    });
    if state.watches.is_empty() {
        state.republish_at = None;
    }
    condvar.notify_one();
}

fn stop_keeping_holder_record_if_generation(record: &Path, generation: u64) -> bool {
    let mut records = lock_or_recover(held_records());
    if records
        .get(record)
        .is_none_or(|current| current.generation != generation)
    {
        return false;
    }
    records.remove(record);
    remove_watches_for_record(record);
    true
}

/// Stops re-publishing `record` once its last hold is released.
pub fn stop_keeping_holder_record(record: &Path) {
    let mut records = lock_or_recover(held_records());
    records.remove(record);
    remove_watches_for_record(record);
}

#[cfg(test)]
mod test_support {
    use super::*;
    use std::cell::RefCell;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::{self, Receiver, Sender};

    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static PAUSED: AtomicBool = AtomicBool::new(false);
    static OBSERVERS: OnceLock<Mutex<Vec<Sender<Vec<PathBuf>>>>> = OnceLock::new();
    static RETIRED_OBSERVERS: OnceLock<Mutex<Vec<Sender<Vec<PathBuf>>>>> = OnceLock::new();

    type BeforeRenameHook = Box<dyn FnOnce(&Path, &Path)>;

    thread_local! {
        static BEFORE_RENAME: RefCell<Option<BeforeRenameHook>> = const { RefCell::new(None) };
    }

    /// Serialises the tests of this module: the pause gate and the thread-local seam are process-wide.
    pub(super) async fn serialize() -> tokio::sync::MutexGuard<'static, ()> {
        SERIAL.lock().await
    }

    pub(super) fn paused() -> bool {
        PAUSED.load(Ordering::SeqCst)
    }

    /// Holds the watch threads off the put-back so a test drives `republish_lost_holder_records` itself.
    pub(super) struct Pause;

    impl Pause {
        pub(super) fn hold() -> Self {
            PAUSED.store(true, Ordering::SeqCst);
            Self
        }
    }

    impl Drop for Pause {
        fn drop(&mut self) {
            PAUSED.store(false, Ordering::SeqCst);
        }
    }

    pub(super) fn subscribe() -> Receiver<Vec<PathBuf>> {
        let (sender, receiver) = mpsc::channel();
        OBSERVERS
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(sender);
        receiver
    }

    pub(super) fn notify(restored: &[PathBuf]) {
        if restored.is_empty() {
            return;
        }
        if let Some(observers) = OBSERVERS.get() {
            observers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|observer| observer.send(restored.to_vec()).is_ok());
        }
    }

    pub(super) fn subscribe_retired() -> Receiver<Vec<PathBuf>> {
        let (sender, receiver) = mpsc::channel();
        RETIRED_OBSERVERS
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(sender);
        receiver
    }

    pub(super) fn notify_retired(retired: &[PathBuf]) {
        if retired.is_empty() {
            return;
        }
        if let Some(observers) = RETIRED_OBSERVERS.get() {
            observers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|observer| observer.send(retired.to_vec()).is_ok());
        }
    }

    pub(super) fn watches_contain(path: &Path) -> bool {
        lock_or_recover(&watcher_sync().0)
            .watches
            .contains_key(path)
    }

    /// Runs `hook` once between writing a record's temporary file and renaming it onto the record.
    pub(super) fn set_before_rename(hook: impl FnOnce(&Path, &Path) + 'static) {
        BEFORE_RENAME.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn take_before_rename() -> Option<BeforeRenameHook> {
        BEFORE_RENAME.with(|slot| slot.borrow_mut().take())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::Result;
    use crate::schedule::runner_lease::{
        Holder, ProcessProbes, hold_session_file_with_identity, session_holders_dir,
    };
    use crate::schedule::store::RunnerIdentity;
    use crate::session_holder_records::{
        HolderGeneration, SessionHolderProbes, live_session_holders,
    };
    use crate::session_write_fence::{advance_session_fence, read_session_fence};
    use std::time::Duration;

    /// The holder identity these tests publish: another pid the probes confirm alive with a matching start.
    fn holder_identity() -> Holder {
        Holder {
            pid: 101,
            boot_at_ms: 100_000,
            process_started_at_ms: 1_000_000,
            boot_id: None,
        }
    }

    struct Probes {
        /// Whether the holder's host generation has ended.
        ended: bool,
        /// Whether the holder's process start can be read; unreadable makes the holder unproven.
        start_readable: bool,
    }

    #[async_trait::async_trait]
    impl ProcessProbes for Probes {
        fn own_identity(&self) -> RunnerIdentity {
            RunnerIdentity {
                pid: 202,
                process_started_at_ms: 2_000_000,
            }
        }
        fn boot_at_ms(&self) -> u64 {
            100_000
        }
        fn now(&self) -> u64 {
            2_000_000
        }
        fn pid_alive(&self, pid: u32) -> Result<bool> {
            Ok(pid == 101)
        }
        fn delivery_group_alive(&self, _: u32) -> Result<bool> {
            Ok(false)
        }
        async fn process_start_ms(&self, pid: u32) -> Result<Option<u64>> {
            Ok((self.start_readable && pid == 101).then_some(1_000_000))
        }
    }

    #[async_trait::async_trait]
    impl SessionHolderProbes for Probes {
        async fn holder_ended(&self, _: &HolderGeneration) -> bool {
            self.ended
        }
    }

    fn live_probes() -> Probes {
        Probes {
            ended: false,
            start_readable: true,
        }
    }

    fn held_session() -> Result<(tempfile::TempDir, PathBuf, PathBuf)> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.jsonl");
        let record = session_holders_dir(&file, "s")?.join("101.json");
        Ok((dir, file, record))
    }

    async fn holder_pids(file: &Path) -> Result<Vec<u32>> {
        let probes = live_probes();
        Ok(live_session_holders(file, "s", &probes)
            .await?
            .into_iter()
            .map(|holder| holder.pid)
            .collect())
    }

    #[tokio::test]
    async fn restores_the_held_record_after_its_whole_holders_root_is_deleted() -> Result<()> {
        let _serial = test_support::serialize().await;
        let _pause = test_support::Pause::hold();
        let (_dir, file, record) = held_session()?;
        let hold = hold_session_file_with_identity(
            &file,
            "s",
            "/work",
            false,
            holder_identity(),
            0,
            None,
        )?;
        let content = std::fs::read_to_string(&record)?;
        let holders_root = record
            .parent()
            .and_then(Path::parent)
            .expect("holders root");
        std::fs::remove_dir_all(holders_root)?;
        assert!(!record.try_exists()?);

        // The sweep's count is process-wide: another test in this binary may hold a record this sweep restores,
        // so each case reads the record it owns.
        let _restored = republish_lost_holder_records().await;

        assert_eq!(std::fs::read_to_string(&record)?, content);
        assert_eq!(holder_pids(&file).await?, vec![101]);
        drop(hold);
        Ok(())
    }

    #[tokio::test]
    async fn puts_a_removed_record_back_on_its_own() -> Result<()> {
        let _serial = test_support::serialize().await;
        let (_dir, file, record) = held_session()?;
        let restored = test_support::subscribe();
        let hold = hold_session_file_with_identity(
            &file,
            "s",
            "/work",
            false,
            holder_identity(),
            0,
            None,
        )?;

        std::fs::remove_file(&record)?;
        let put_back = restored
            .recv_timeout(Duration::from_secs(5))
            .expect("the watch thread puts the removed record back");
        assert!(put_back.contains(&record), "{put_back:?}");

        assert_eq!(holder_pids(&file).await?, vec![101]);
        drop(hold);
        Ok(())
    }

    #[tokio::test]
    async fn never_brings_back_a_session_whose_directory_was_removed() -> Result<()> {
        let _serial = test_support::serialize().await;
        let _pause = test_support::Pause::hold();
        let (dir, file, record) = held_session()?;
        let hold = hold_session_file_with_identity(
            &file,
            "s",
            "/work",
            false,
            holder_identity(),
            0,
            None,
        )?;
        let session_dir = dir.path().to_owned();
        std::fs::remove_dir_all(&session_dir)?;

        let _restored = republish_lost_holder_records().await;
        assert!(
            !record.try_exists()?,
            "the removed session is never revived"
        );
        assert!(!session_dir.try_exists()?);
        drop(hold);
        Ok(())
    }

    #[tokio::test]
    async fn keeps_a_write_failure_for_one_record_inside_the_repair_and_still_restores_the_others()
    -> Result<()> {
        let _serial = test_support::serialize().await;
        let _pause = test_support::Pause::hold();
        let (_first_dir, first_file, first_record) = held_session()?;
        let (_second_dir, second_file, second_record) = held_session()?;
        let blocked = hold_session_file_with_identity(
            &first_file,
            "s",
            "/work",
            false,
            holder_identity(),
            0,
            None,
        )?;
        let healthy = hold_session_file_with_identity(
            &second_file,
            "s",
            "/work",
            false,
            holder_identity(),
            0,
            None,
        )?;
        let blocked_root = first_record
            .parent()
            .and_then(Path::parent)
            .expect("holders root")
            .to_owned();
        let healthy_root = second_record
            .parent()
            .and_then(Path::parent)
            .expect("holders root")
            .to_owned();
        std::fs::remove_dir_all(&blocked_root)?;
        std::fs::write(&blocked_root, "not a directory")?;
        std::fs::remove_dir_all(&healthy_root)?;

        let _restored = republish_lost_holder_records().await;

        assert!(
            !first_record.exists(),
            "the blocked record's write failure stays inside its own repair"
        );
        assert_eq!(std::fs::read_to_string(&blocked_root)?, "not a directory");
        assert!(second_record.try_exists()?);
        assert_eq!(holder_pids(&second_file).await?, vec![101]);
        std::fs::remove_file(&blocked_root)?;
        drop(blocked);
        drop(healthy);
        Ok(())
    }

    #[tokio::test]
    async fn never_puts_back_a_record_a_takeover_revoked_by_advancing_the_write_fence() -> Result<()>
    {
        let _serial = test_support::serialize().await;
        let _pause = test_support::Pause::hold();
        let (_dir, file, record) = held_session()?;
        let hold = hold_session_file_with_identity(
            &file,
            "s",
            "/work",
            false,
            holder_identity(),
            0,
            None,
        )?;
        advance_session_fence(&file.to_string_lossy())?;
        std::fs::remove_file(&record)?;

        let _restored = republish_lost_holder_records().await;

        assert!(!record.try_exists()?);
        assert!(holder_pids(&file).await?.is_empty());
        drop(hold);
        Ok(())
    }

    #[tokio::test]
    async fn withdraws_a_put_back_a_takeover_revoked_while_it_was_in_flight() -> Result<()> {
        let _serial = test_support::serialize().await;
        let _pause = test_support::Pause::hold();
        let (_dir, file, record) = held_session()?;
        let hold = hold_session_file_with_identity(
            &file,
            "s",
            "/work",
            false,
            holder_identity(),
            0,
            None,
        )?;
        let file_text = file.to_string_lossy().into_owned();
        let fence_before = read_session_fence(&file_text)?;
        std::fs::remove_file(&record)?;
        let takeover_record = record.clone();
        test_support::set_before_rename(move |_, _| {
            // Another host generation takes the session over while this put-back is between its fence check and
            // its rename: it advances the fence first, then finishes reclaiming the record.
            advance_session_fence(&file_text).expect("advance the fence");
            let _ = std::fs::remove_file(&takeover_record);
        });

        let _restored = republish_lost_holder_records().await;

        assert_ne!(read_session_fence(&file.to_string_lossy())?, fence_before);
        assert!(!record.try_exists()?);
        assert!(holder_pids(&file).await?.is_empty());
        drop(hold);
        Ok(())
    }

    #[tokio::test]
    async fn keeps_a_fenced_out_holders_record_absent_after_its_own_put_back_runs() -> Result<()> {
        let _serial = test_support::serialize().await;
        let (_dir, file, record) = held_session()?;
        let hold = hold_session_file_with_identity(
            &file,
            "s",
            "/work",
            false,
            holder_identity(),
            0,
            None,
        )?;
        let fence_before = read_session_fence(&file.to_string_lossy())?;
        // An unprovable holder whose host generation ended is reclaimed behind an advanced fence.
        let reclaiming = Probes {
            ended: true,
            start_readable: false,
        };
        assert!(
            live_session_holders(&file, "s", &reclaiming)
                .await?
                .is_empty()
        );
        assert_ne!(read_session_fence(&file.to_string_lossy())?, fence_before);
        assert!(!record.try_exists()?);

        let _restored = republish_lost_holder_records().await;

        assert!(!record.try_exists()?);
        assert!(holder_pids(&file).await?.is_empty());
        drop(hold);
        Ok(())
    }

    #[tokio::test]
    async fn never_re_publishes_a_record_after_its_hold_is_released() -> Result<()> {
        let _serial = test_support::serialize().await;
        let (_dir, file, record) = held_session()?;
        std::fs::write(&file, "{}\n")?;
        let hold =
            hold_session_file_with_identity(&file, "s", "/work", true, holder_identity(), 0, None)?;
        drop(hold);

        let _restored = republish_lost_holder_records().await;

        assert!(!record.try_exists()?);
        assert!(holder_pids(&file).await?.is_empty());
        assert!(file.try_exists()?);
        Ok(())
    }

    #[tokio::test]
    async fn release_during_put_back_leaves_no_record_and_no_watch() -> Result<()> {
        let _serial = test_support::serialize().await;
        let _pause = test_support::Pause::hold();
        let (_dir, file, record) = held_session()?;
        let hold = hold_session_file_with_identity(
            &file,
            "s",
            "/work",
            false,
            holder_identity(),
            0,
            None,
        )?;
        let holder_dir = record.parent().expect("holder dir").to_owned();
        std::fs::remove_file(&record)?;
        let mut hold_slot = Some(hold);
        test_support::set_before_rename(move |_, _| {
            drop(hold_slot.take());
        });

        let restored = republish_now();

        assert!(!restored.contains(&record), "{restored:?}");
        assert!(!record.try_exists()?);
        assert!(holder_pids(&file).await?.is_empty());
        assert!(!test_support::watches_contain(&holder_dir));
        Ok(())
    }

    #[tokio::test]
    async fn re_publishes_a_record_removed_twice_in_a_row() -> Result<()> {
        let _serial = test_support::serialize().await;
        let (_dir, file, record) = held_session()?;
        let restored = test_support::subscribe();
        let hold = hold_session_file_with_identity(
            &file,
            "s",
            "/work",
            false,
            holder_identity(),
            0,
            None,
        )?;

        for round in 0..2 {
            std::fs::remove_file(&record)?;
            let put_back = restored
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|_| panic!("round {round}: the watch thread puts the record back"));
            assert!(put_back.contains(&record), "round {round}: {put_back:?}");
            assert_eq!(holder_pids(&file).await?, vec![101]);
        }
        drop(hold);
        Ok(())
    }

    #[tokio::test]
    async fn retires_session_dir_watch_when_session_dir_is_removed_after_holders_root() -> Result<()>
    {
        let _serial = test_support::serialize().await;
        let (dir, file, record) = held_session()?;
        let session_dir = dir.path().to_owned();
        let holder_dir = record.parent().expect("holder dir").to_owned();
        let holders_root = holder_dir.parent().expect("holders root").to_owned();
        let retired = test_support::subscribe_retired();
        let hold = hold_session_file_with_identity(
            &file,
            "s",
            "/work",
            false,
            holder_identity(),
            0,
            None,
        )?;
        assert!(test_support::watches_contain(&session_dir));

        // Replace `session-holders` with a regular file so the watch observes `last_holders_present = false`
        // and `republish_now` cannot recreate it; `HolderDir` retires on that exact poll tick.
        std::fs::remove_dir_all(&holders_root)?;
        std::fs::write(&holders_root, "blocked")?;
        let first_retired = retired
            .recv_timeout(Duration::from_secs(5))
            .expect("holder dir watch retires");
        assert!(first_retired.contains(&holder_dir), "{first_retired:?}");
        assert!(test_support::watches_contain(&session_dir));

        // Removing `session_dir` afterwards must still retire the `SessionDir` watch even though
        // `last_holders_present` is already false.
        std::fs::remove_dir_all(&session_dir)?;
        let second_retired = retired
            .recv_timeout(Duration::from_secs(5))
            .expect("session dir watch retires");
        assert!(second_retired.contains(&session_dir), "{second_retired:?}");
        assert!(!test_support::watches_contain(&session_dir));
        drop(hold);
        Ok(())
    }

    #[tokio::test]
    async fn unreadable_fence_at_registration_is_treated_as_revoked_even_when_unfenced()
    -> Result<()> {
        let _serial = test_support::serialize().await;
        let _pause = test_support::Pause::hold();
        let (_dir, file, record) = held_session()?;
        let fence_path = crate::session_write_fence::session_fence_file(&file.to_string_lossy());
        // Making the fence path a directory forces `read_session_fence` to return Err at registration.
        std::fs::create_dir(&fence_path)?;
        let hold = hold_session_file_with_identity(
            &file,
            "s",
            "/work",
            false,
            holder_identity(),
            0,
            None,
        )?;
        // Once removed, `read_session_fence` reports unfenced `""`; the failed initial read must still
        // treat the hold as revoked rather than matching `"" == ""`.
        std::fs::remove_dir(&fence_path)?;
        std::fs::remove_file(&record)?;

        let restored = republish_now();

        assert!(!restored.contains(&record), "{restored:?}");
        assert!(!record.try_exists()?);
        drop(hold);
        Ok(())
    }
}
