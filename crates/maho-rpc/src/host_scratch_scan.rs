//! The scratch-directory read the host cleanup shares (senpi `host-scratch-scan.ts`, senpi a9289e01ee).
//!
//! Overlapping cleanups visit the same temporary roots before the endpoint lock. Only the directory read in
//! progress is shared; each reaper still verifies the entries itself. A read stays shared only while it is in
//! flight and is dropped on completion or failure, so a missing root is read again by the next sweep. The fork has
//! no bind-alias directories (no `host-socket-bind` alias reaper), so only internal hop names are collected.
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

/// One read of a root: `None` while it runs, then the internal hop names or the read's failure.
type Scan = (Mutex<Option<Result<Vec<String>, String>>>, Condvar);

/// The reads in flight, by root.
static SCANNING: Mutex<Option<HashMap<PathBuf, Arc<Scan>>>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read_internal_names(root: &Path) -> io::Result<Vec<String>> {
    let mut internal = Vec::new();
    for entry in std::fs::read_dir(root)?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(crate::host_lifecycle::INTERNAL_HOST_DIR_PREFIX) {
            internal.push(name);
        }
    }
    Ok(internal)
}

/// The internal hop names under `root`, joining a read of the same root that is already in flight.
pub fn host_scratch_names(root: &Path) -> io::Result<Vec<String>> {
    host_scratch_names_with(root, read_internal_names)
}

struct LeaderGuard<'a> {
    root: &'a Path,
    scan: &'a Scan,
    settled: bool,
}

impl Drop for LeaderGuard<'_> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let (outcome, settled) = self.scan;
        *lock(outcome) = Some(Err("host scratch scan panicked".to_owned()));
        if let Some(scanning) = lock(&SCANNING).as_mut() {
            scanning.remove(self.root);
        }
        settled.notify_all();
    }
}

/// [`host_scratch_names`] with the directory read injected, so a test can hold a read in flight.
fn host_scratch_names_with(
    root: &Path,
    read: impl FnOnce(&Path) -> io::Result<Vec<String>>,
) -> io::Result<Vec<String>> {
    let (scan, leads) = {
        let mut scanning = lock(&SCANNING);
        let scanning = scanning.get_or_insert_with(HashMap::new);
        match scanning.get(root) {
            Some(scan) => (Arc::clone(scan), false),
            None => {
                let scan: Arc<Scan> = Arc::default();
                scanning.insert(root.to_path_buf(), Arc::clone(&scan));
                (scan, true)
            }
        }
    };
    let (outcome, settled) = &*scan;
    if leads {
        let mut guard = LeaderGuard {
            root,
            scan: &scan,
            settled: false,
        };
        let read = read(root).map_err(|error| error.to_string());
        *lock(outcome) = Some(read.clone());
        if let Some(scanning) = lock(&SCANNING).as_mut() {
            scanning.remove(root);
        }
        guard.settled = true;
        settled.notify_all();
        return read.map_err(io::Error::other);
    }
    let mut outcome = lock(outcome);
    loop {
        if let Some(read) = outcome.as_ref() {
            return read.clone().map_err(io::Error::other);
        }
        outcome = settled
            .wait(outcome)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many holders the in-flight read of `root` has: the registry, its leader and every joined reader.
    fn holders(root: &Path) -> usize {
        lock(&SCANNING)
            .as_ref()
            .and_then(|scanning| scanning.get(root))
            .map_or(0, Arc::strong_count)
    }

    #[test]
    fn only_internal_hop_names_are_collected() {
        let temp = tempfile::tempdir().unwrap();
        let prefix = crate::host_lifecycle::INTERNAL_HOST_DIR_PREFIX;
        std::fs::create_dir(temp.path().join(format!("{prefix}aaa"))).unwrap();
        std::fs::create_dir(temp.path().join("unrelated")).unwrap();
        assert_eq!(
            host_scratch_names(temp.path()).unwrap(),
            [format!("{prefix}aaa")]
        );
    }

    /// senpi issue-8933: a missing root fails that sweep only; the next sweep reads it again.
    #[test]
    fn a_missing_root_is_read_again_by_the_next_sweep() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("missing");
        assert!(host_scratch_names(&root).is_err());
        std::fs::create_dir(&root).unwrap();
        assert_eq!(host_scratch_names(&root).unwrap(), Vec::<String>::new());
    }

    /// senpi issue-8933: an overlapping cleanup joins the read in flight instead of reading the root again.
    #[test]
    fn an_overlapping_cleanup_joins_the_read_in_flight() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let (started, reading) = std::sync::mpsc::channel();
        let leader = {
            let root = root.clone();
            std::thread::spawn(move || {
                host_scratch_names_with(&root, |root| {
                    started.send(()).unwrap();
                    // The read stays in flight until the overlapping cleanup has joined it.
                    while holders(root) < 3 {
                        std::thread::yield_now();
                    }
                    Ok(vec!["joined".to_owned()])
                })
            })
        };
        reading.recv().unwrap();
        let joined =
            host_scratch_names_with(&root, |_| panic!("a joined cleanup never reads the root"));
        assert_eq!(joined.unwrap(), ["joined"]);
        assert_eq!(leader.join().unwrap().unwrap(), ["joined"]);
        assert_eq!(holders(&root), 0);
    }

    #[test]
    fn a_panicking_leader_releases_waiting_readers_instead_of_deadlocking() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let (started, reading) = std::sync::mpsc::channel();
        let leader = {
            let root = root.clone();
            std::thread::spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = host_scratch_names_with(&root, |root| {
                        started.send(()).unwrap();
                        while holders(root) < 3 {
                            std::thread::yield_now();
                        }
                        panic!("simulated scan panic");
                    });
                }));
            })
        };
        reading.recv().unwrap();
        let joined = host_scratch_names_with(&root, |_| Ok(vec!["never".to_owned()]));
        assert!(joined.is_err());
        leader.join().unwrap();
        assert_eq!(holders(&root), 0);
    }
}
