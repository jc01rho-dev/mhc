//! Put-back for this process's session holder record: senpi `packages/coding-agent/src/core/session-holder-republish.ts`
//! (omo#16533, senpi#8510/#8520). Ports the final upstream state of `dd9c9c96b2`.
//!
//! A record is published once when a session is opened, but another process can remove it while this one still
//! holds the session (a second host that opened the same session unloads it and takes the emptied directory with
//! it). Nothing else would ever publish it again, so every proof of who holds the session fails until this process
//! exits. Each held record is watched and published again once it is gone.
//!
//! Upstream watches with `fs.watch`. `maho-core` has no `notify` dependency and `[workspace.lints.rust]
//! unsafe_code = "forbid"` rules out inotify by hand, so the watch is this crate's std-thread watcher pattern
//! (`file_lock.rs` heartbeat): one detached thread per watched path polls the directory state on a backup cadence
//! and runs the same debounced put-back.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};

use crate::session_write_fence::read_session_fence;

/// A put-back waits out the removal that triggered it: a session directory being deleted reports its holder record
/// gone before the delete is done, and writing it back then would fail the delete (ENOTEMPTY) and revive the session.
const PUT_BACK_DELAY_MS: u64 = 250;
/// Backup poll of the std-thread watch: std has no directory events without `notify`, so the watch thread compares
/// the watched directory's state on this cadence and debounces for [`PUT_BACK_DELAY_MS`] before putting back.
const WATCH_POLL_MS: u64 = 100;

#[derive(Clone, Debug)]
struct HeldRecord {
    holder_dir: PathBuf,
    identity: String,
    session_file: String,
    /// The session file's write-fence token when the record was published; a takeover replaces it (senpi#3652).
    fence: String,
}

fn held_records() -> &'static Mutex<HashMap<PathBuf, HeldRecord>> {
    static RECORDS: OnceLock<Mutex<HashMap<PathBuf, HeldRecord>>> = OnceLock::new();
    RECORDS.get_or_init(|| Mutex::new(HashMap::new()))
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
    id: u64,
    /// Holding the sender keeps the watch thread's stop channel open; dropping the entry ends the thread.
    _stop: Sender<()>,
    records: HashSet<PathBuf>,
}

fn watches() -> &'static Mutex<HashMap<PathBuf, WatchEntry>> {
    static WATCHES: OnceLock<Mutex<HashMap<PathBuf, WatchEntry>>> = OnceLock::new();
    WATCHES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_watch_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::SeqCst)
}

fn lock_or_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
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
    Ok(read_session_fence(&held.session_file)? != held.fence)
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
    if let Err(error) = std::fs::rename(&temp, record) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    // Released while this write was in flight: the record must not outlive its hold.
    let still_held = lock_or_recover(held_records()).contains_key(record);
    if !still_held {
        let _ = std::fs::remove_file(record);
    }
    // Revoked while this write was in flight (review of senpi#8520): a takeover that advanced the fence after the
    // check in `repair_one` may already have finished, so the rename above resurrected a record it removed. A
    // takeover advances the fence before it removes a record (`live_holders`), so a fence still unchanged here means
    // any takeover's removal comes after this rename and takes the record with it; a moved fence withdraws it.
    if revoked(held)? {
        stop_keeping_holder_record(record);
        match std::fs::remove_file(record) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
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
            stop_keeping_holder_record(record);
        }
        return Ok(false);
    }
    if revoked(held)? {
        stop_keeping_holder_record(record);
        return Ok(false);
    }
    let still_held = lock_or_recover(held_records()).contains_key(record);
    if !still_held || !put_back(record, held)? {
        return Ok(false);
    }
    watch_path(&held.holder_dir, record, WatchKind::HolderDir);
    Ok(true)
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
    #[cfg(test)]
    test_support::notify(&restored);
    restored
}

/// Re-publishes every record this process still holds that is missing from disk; returns how many it restored. A
/// record another writer replaced is no longer this hold's to guard: only one that disappeared is put back.
pub async fn republish_lost_holder_records() -> usize {
    republish_now().len()
}

fn watch_records(path: &Path, id: u64) -> Option<HashSet<PathBuf>> {
    lock_or_recover(watches())
        .get(path)
        .filter(|entry| entry.id == id)
        .map(|entry| entry.records.clone())
}

fn drop_watch(path: &Path, only_id: Option<u64>) {
    let mut watches = lock_or_recover(watches());
    if only_id.is_some_and(|id| watches.get(path).is_none_or(|entry| entry.id != id)) {
        return;
    }
    // Dropping the entry drops its stop sender, so the watch thread's `recv_timeout` returns at once.
    watches.remove(path);
}

/// Watches `path` for `record`; a watch whose directory was removed is dropped and taken again at the next put-back.
fn watch_path(path: &Path, record: &Path, kind: WatchKind) -> bool {
    let mut watches = lock_or_recover(watches());
    if let Some(entry) = watches.get_mut(path) {
        entry.records.insert(record.to_owned());
        return true;
    }
    if !path.is_dir() {
        return false;
    }
    let id = next_watch_id();
    let (stop, stopped) = mpsc::channel::<()>();
    let watched = path.to_owned();
    let spawned = std::thread::Builder::new()
        .name("session-holder-watch".to_owned())
        .spawn(move || watch_loop(watched, kind, id, stopped));
    if spawned.is_err() {
        return false;
    }
    watches.insert(
        path.to_owned(),
        WatchEntry {
            id,
            _stop: stop,
            records: HashSet::from([record.to_owned()]),
        },
    );
    true
}

fn watch_loop(path: PathBuf, kind: WatchKind, id: u64, stop: Receiver<()>) {
    let mut last_missing: HashSet<PathBuf> = HashSet::new();
    let mut last_holders_present = true;
    let poll = std::time::Duration::from_millis(WATCH_POLL_MS);
    let delay = std::time::Duration::from_millis(PUT_BACK_DELAY_MS);
    loop {
        match stop.recv_timeout(poll) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
        // The entry is inserted right after the thread spawns; a removed entry's stop sender is dropped, so the
        // `recv_timeout` above ends this thread at once.
        let Some(records) = watch_records(&path, id) else {
            continue;
        };
        let (changed, retire) = match kind {
            WatchKind::HolderDir => {
                if path.is_dir() {
                    let current: HashSet<PathBuf> = records
                        .into_iter()
                        .filter(|record| record.try_exists().is_ok_and(|exists| !exists))
                        .collect();
                    let changed = current != last_missing;
                    last_missing = current;
                    (changed, false)
                } else {
                    (true, true)
                }
            }
            WatchKind::SessionDir => {
                let present = path.join("session-holders").is_dir();
                let changed = present != last_holders_present;
                last_holders_present = present;
                (changed, !path.is_dir())
            }
        };
        if !changed {
            continue;
        }
        #[cfg(test)]
        {
            if test_support::paused() {
                continue;
            }
        }
        if retire {
            // A watch whose directory was removed is dropped and taken again at the next put-back.
            drop_watch(&path, Some(id));
            std::thread::sleep(delay);
            republish_now();
            return;
        }
        // A put-back waits out the removal that triggered it; releasing the last hold ends this watch at once.
        if matches!(
            stop.recv_timeout(delay),
            Ok(()) | Err(RecvTimeoutError::Disconnected)
        ) {
            return;
        }
        republish_now();
    }
}

/// Keeps `record` published while this process holds `session_file`, with `identity` as its content.
pub fn keep_holder_record_published(record: &Path, identity: &str, session_file: &str) {
    let Some(holder_dir) = record.parent().map(Path::to_owned) else {
        return;
    };
    // A fence the read cannot take is stored empty: the next repair then treats the session as taken over.
    let fence = read_session_fence(session_file).unwrap_or_default();
    lock_or_recover(held_records()).insert(
        record.to_owned(),
        HeldRecord {
            holder_dir: holder_dir.clone(),
            identity: identity.to_owned(),
            session_file: session_file.to_owned(),
            fence,
        },
    );
    watch_path(&holder_dir, record, WatchKind::HolderDir);
    // A removal of the whole `session-holders` tree takes the holder directory's own watch with it.
    if let Some(session_dir) = holder_dir.parent().and_then(Path::parent) {
        watch_path(session_dir, record, WatchKind::SessionDir);
    }
}

/// Stops re-publishing `record` once its last hold is released.
pub fn stop_keeping_holder_record(record: &Path) {
    lock_or_recover(held_records()).remove(record);
    let mut watches = lock_or_recover(watches());
    let mut finished = Vec::new();
    for (path, entry) in watches.iter_mut() {
        entry.records.remove(record);
        if entry.records.is_empty() {
            finished.push(path.clone());
        }
    }
    for path in finished {
        // Dropping the entry drops its stop sender, so the watch thread returns at once.
        watches.remove(&path);
    }
}

#[cfg(test)]
mod test_support {
    use super::*;
    use std::cell::RefCell;
    use std::sync::atomic::AtomicBool;

    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static PAUSED: AtomicBool = AtomicBool::new(false);
    static OBSERVERS: OnceLock<Mutex<Vec<Sender<Vec<PathBuf>>>>> = OnceLock::new();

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
}
