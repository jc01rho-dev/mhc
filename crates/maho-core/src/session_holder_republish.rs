//! A live session holder re-publishes a holder record another process removed (senpi#8510).
//!
//! A record is published once, when the session is held, and was never checked again. When another process removed it
//! (a second host that opened and then unloaded the same session took the emptied directory with it), nothing proved
//! that the live process still held the session, and seat registries refused it until that process exited
//! (oh-my-openagent#16533). Every published record is registered here with the hold that owns it, and a pass rewrites a
//! record that is missing from disk; a record that is present is left exactly as it is, whoever wrote it, and an entry
//! whose last hold was released is dropped instead of resurrected.
//!
//! Upstream arms an unref'd 30 s timer per process; the native port starts one detached thread on the first
//! registration, and the thread ends when the last hold is released. [`republish_held_records`] is the pass itself, so a
//! test drives it directly and never waits for a clock.
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

/// How often a held record missing from disk is written again (senpi `REPUBLISH_INTERVAL_MS`).
pub const HOLDER_REPUBLISH_INTERVAL_MS: u64 = 30_000;

struct Entry {
    path: PathBuf,
    text: String,
    /// The hold that published the record: a pass drops the entry once every hold is gone.
    hold: Weak<()>,
}

#[derive(Default)]
struct Registry {
    entries: Vec<Entry>,
    /// Whether the detached republishing thread is running.
    ticking: bool,
}

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Registry::default()))
}

fn lock() -> std::sync::MutexGuard<'static, Registry> {
    registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Registers the record at `path` with the text it was published with. The returned guard is the hold: the record is
/// re-published while it is alive and dropped from the registry once it is released.
pub fn register_held_record(path: PathBuf, text: String) -> Arc<()> {
    let hold = Arc::new(());
    let mut state = lock();
    state
        .entries
        .retain(|entry| entry.hold.strong_count() > 0 && entry.path != path);
    state.entries.push(Entry {
        path,
        text,
        hold: Arc::downgrade(&hold),
    });
    if !state.ticking && spawn_republisher().is_ok() {
        state.ticking = true;
    }
    hold
}

/// Rewrites every held record that is missing from disk; a released hold's entry is dropped instead of written.
/// Returns how many records were written again.
pub fn republish_held_records() -> usize {
    let pending: Vec<(PathBuf, String)> = {
        let mut state = lock();
        state.entries.retain(|entry| entry.hold.strong_count() > 0);
        state
            .entries
            .iter()
            .map(|entry| (entry.path.clone(), entry.text.clone()))
            .collect()
    };
    let mut rewritten = 0;
    for (path, text) in pending {
        if path.try_exists().unwrap_or(false) {
            continue;
        }
        if let Some(parent) = path.parent() {
            let _ = crate::schedule::store::ensure_dir(parent);
        }
        if crate::schedule::store::write_atomic(&path, &text).is_ok() {
            rewritten += 1;
        }
    }
    rewritten
}

/// Whether anything is registered; a test asserts the registry empties itself instead of leaking.
pub fn held_record_count() -> usize {
    lock()
        .entries
        .iter()
        .filter(|entry| entry.hold.strong_count() > 0)
        .count()
}

/// Starts the detached republishing thread; the caller holds the registry lock, so `ticking` flips exactly once.
#[cfg(not(test))]
fn spawn_republisher() -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("session-holder-republish".into())
        .spawn(|| {
            loop {
                std::thread::sleep(Duration::from_millis(HOLDER_REPUBLISH_INTERVAL_MS));
                republish_held_records();
                let mut state = lock();
                // The last hold was released: end the thread. A later registration starts a new one.
                if state.entries.is_empty() {
                    state.ticking = false;
                    return;
                }
            }
        })
        .map(|_| ())
}

/// A test drives [`republish_held_records`] itself: a clock would rewrite records under the assertions.
#[cfg(test)]
fn spawn_republisher() -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// The registry is process-wide, so these tests never run beside each other.
    fn exclusive() -> std::sync::MutexGuard<'static, ()> {
        static GATE: Mutex<()> = Mutex::new(());
        GATE.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn republishes_a_removed_record_and_leaves_a_present_one_alone() {
        let _gate = exclusive();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("4242.json");
        fs::write(&path, "{\"pid\":4242}").unwrap();
        let hold = register_held_record(path.clone(), "{\"pid\":4242}".into());

        fs::remove_file(&path).unwrap();
        assert_eq!(republish_held_records(), 1);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"pid\":4242}");

        // A record another process rewrote is present, so it is never overwritten.
        fs::write(&path, "{\"pid\":4242,\"host_instance\":\"other\"}").unwrap();
        assert_eq!(republish_held_records(), 0);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\"pid\":4242,\"host_instance\":\"other\"}"
        );
        drop(hold);
    }

    #[test]
    fn a_released_hold_is_dropped_instead_of_resurrected() {
        let _gate = exclusive();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("4243.json");
        fs::write(&path, "{\"pid\":4243}").unwrap();
        let hold = register_held_record(path.clone(), "{\"pid\":4243}".into());
        assert_eq!(held_record_count(), 1);

        fs::remove_file(&path).unwrap();
        drop(hold);
        // The release unlinked the record; the pass must not write it back.
        assert_eq!(republish_held_records(), 0);
        assert!(!path.exists());
        assert_eq!(held_record_count(), 0);
    }

    #[test]
    fn re_registering_one_path_keeps_a_single_entry() {
        let _gate = exclusive();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("4244.json");
        fs::write(&path, "{}").unwrap();
        let first = register_held_record(path.clone(), "{\"pid\":4244}".into());
        let _second = register_held_record(path.clone(), "{\"pid\":4244}".into());
        assert_eq!(held_record_count(), 1);
        drop(first);
        fs::remove_file(&path).unwrap();
        assert_eq!(republish_held_records(), 1);
    }
}
