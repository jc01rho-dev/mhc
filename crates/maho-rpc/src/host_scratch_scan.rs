//! Shared scratch-directory scan for the host cleanup reapers (senpi `host-scratch-scan.ts`).
//!
//! Both reapers visit the same temporary roots before the endpoint lock. Share only the directory read in
//! progress; each reaper still verifies the entries itself. A scan is cached for as long as it is in flight and
//! removed on completion or failure, so a missing root is retried by the next sweep (senpi#a9289e01ee).
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

/// The bind-alias prefix (senpi `ALIAS_PREFIX`).
pub const ALIAS_PREFIX: &str = "senpi-bind-";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScratchNames {
    pub internal: Vec<String>,
    pub aliases: Vec<String>,
}

struct Slot {
    state: Mutex<SlotState>,
    cv: Condvar,
}

enum SlotState {
    Pending,
    Done(Result<ScratchNames, String>),
}

static SCANNING: Mutex<Option<HashMap<PathBuf, Arc<Slot>>>> = Mutex::new(None);

fn scan_root(root: &Path) -> io::Result<ScratchNames> {
    use crate::host_lifecycle::INTERNAL_HOST_DIR_PREFIX;
    let mut internal = Vec::new();
    let mut aliases = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with(INTERNAL_HOST_DIR_PREFIX) {
            internal.push(name);
        } else if name.starts_with(ALIAS_PREFIX) {
            aliases.push(name);
        }
    }
    Ok(ScratchNames { internal, aliases })
}

/// Read (or join) the in-flight scan of `root`. The directory is read at most once while a scan is running.
pub fn host_scratch_names(root: &Path) -> io::Result<ScratchNames> {
    host_scratch_names_with(root, scan_root)
}

/// Test seam: inject the scan implementation so the in-flight sharing can be exercised deterministically.
pub fn host_scratch_names_with<F>(root: &Path, scan: F) -> io::Result<ScratchNames>
where
    F: FnOnce(&Path) -> io::Result<ScratchNames> + Send + 'static,
{
    let root = root.to_path_buf();
    let (slot, is_leader) = {
        let mut guard = SCANNING.lock().expect("scratch scan lock");
        let map = guard.get_or_insert_with(HashMap::new);
        if let Some(existing) = map.get(&root) {
            (existing.clone(), false)
        } else {
            let slot = Arc::new(Slot {
                state: Mutex::new(SlotState::Pending),
                cv: Condvar::new(),
            });
            map.insert(root.clone(), slot.clone());
            (slot, true)
        }
    };

    if is_leader {
        let result = scan(&root);
        let mapped = match &result {
            Ok(names) => Ok(names.clone()),
            Err(error) => Err(error.to_string()),
        };
        {
            let mut state = slot.state.lock().expect("scratch slot lock");
            *state = SlotState::Done(mapped);
        }
        slot.cv.notify_all();
        {
            let mut guard = SCANNING.lock().expect("scratch scan lock");
            if let Some(map) = guard.as_mut() {
                map.remove(&root);
            }
        }
        result
    } else {
        let mut state = slot.state.lock().expect("scratch slot lock");
        while matches!(*state, SlotState::Pending) {
            state = slot.cv.wait(state).expect("scratch slot wait");
        }
        match &*state {
            SlotState::Done(Ok(names)) => Ok(names.clone()),
            SlotState::Done(Err(message)) => Err(io::Error::other(message.clone())),
            SlotState::Pending => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn partitions_internal_and_alias_names() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(temp.path().join("senpi-rpc-host-internal-aaa")).unwrap();
        std::fs::create_dir(temp.path().join("senpi-bind-abc123")).unwrap();
        std::fs::create_dir(temp.path().join("unrelated")).unwrap();
        let names = host_scratch_names(temp.path()).unwrap();
        assert_eq!(
            names.internal,
            vec!["senpi-rpc-host-internal-aaa".to_string()]
        );
        assert_eq!(names.aliases, vec!["senpi-bind-abc123".to_string()]);
    }

    #[test]
    fn retries_a_missing_root() {
        let temp = tempfile::tempdir().expect("tempdir");
        let missing = temp.path().join("missing");
        assert!(host_scratch_names(&missing).is_err());
        std::fs::create_dir(&missing).unwrap();
        std::fs::create_dir(missing.join("senpi-rpc-host-internal-x")).unwrap();
        let names = host_scratch_names(&missing).unwrap();
        assert_eq!(
            names.internal,
            vec!["senpi-rpc-host-internal-x".to_string()]
        );
    }

    #[test]
    fn shares_an_in_flight_scan() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        std::fs::create_dir(root.join("senpi-rpc-host-internal-a")).unwrap();
        let scans = Arc::new(AtomicUsize::new(0));
        let scan_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let follower_ready = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let scans_l = scans.clone();
        let started_l = scan_started.clone();
        let ready_l = follower_ready.clone();
        let root_l = root.clone();
        // Leader thread performs the scan and blocks until the follower has observed the in-flight slot.
        let leader_handle = std::thread::spawn(move || {
            host_scratch_names_with(&root_l, move |_root: &Path| -> io::Result<ScratchNames> {
                scans_l.fetch_add(1, Ordering::SeqCst);
                started_l.store(true, Ordering::SeqCst);
                while !ready_l.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
                Ok(ScratchNames {
                    internal: vec!["senpi-rpc-host-internal-a".to_string()],
                    aliases: vec![],
                })
            })
        });

        let scans_f = scans.clone();
        let started_f = scan_started.clone();
        let ready_f = follower_ready.clone();
        let root_f = root.clone();
        let follower_handle = std::thread::spawn(move || {
            while !started_f.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            ready_f.store(true, Ordering::SeqCst);
            host_scratch_names_with(&root_f, move |_root: &Path| -> io::Result<ScratchNames> {
                scans_f.fetch_add(1, Ordering::SeqCst);
                Ok(ScratchNames {
                    internal: vec!["senpi-rpc-host-internal-a".to_string()],
                    aliases: vec![],
                })
            })
        });

        let leader_result = leader_handle.join().unwrap();
        let follower_result = follower_handle.join().unwrap();
        assert!(leader_result.is_ok());
        assert!(follower_result.is_ok());
        assert_eq!(scans.load(Ordering::SeqCst), 1);
    }
}
