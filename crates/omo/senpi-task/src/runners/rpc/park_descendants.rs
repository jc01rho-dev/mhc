//! Owned descendants of a parked RPC child (`runners/rpc/park-descendants.ts`).
//!
//! Windows leaves the creator PID on an orphan, and the same PID may already
//! name another process, so every parent edge is proven by a start stamp read and
//! revalidated around a second snapshot before it is accepted.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
use crate::platform::native_process::{WindowsExitObserver, observe_windows_exit};
use crate::platform::native_process::{
    end_windows_descendant, read_parent_pids, read_process_start_time,
};

/// Descendants of `root` (start stamp `born`) whose parent edges hold in both snapshots.
///
/// `start` reads a process's start stamp, `confirm` takes the second parent snapshot, and
/// `exited` is the root's exit time when it has already exited, used to reject children a
/// late writer started after that bound.
pub fn park_descendants<F, C>(
    root: u32,
    born: u64,
    parents: &BTreeMap<u32, u32>,
    start: F,
    confirm: C,
    exited: Option<u64>,
) -> Vec<(u32, u64)>
where
    F: Fn(u32) -> Option<u64>,
    C: Fn() -> Option<BTreeMap<u32, u32>>,
{
    // Preserve parent traversal order in `candidates` so a descendant whose PID happens to be
    // numerically smaller than its parent is still accepted after that parent (upstream does not
    // sort candidates by PID).
    let mut candidates: Vec<(u32, u64)> = Vec::new();
    let mut pending: Vec<(u32, u64)> = vec![(root, born)];
    let mut index = 0;
    while let Some(&(parent, stamp)) = pending.get(index) {
        index += 1;
        for (&pid, &ppid) in parents {
            if ppid != parent
                || pid == root
                || pid == std::process::id()
                || pid == 0
                || candidates.iter().any(|&(existing, _)| existing == pid)
            {
                continue;
            }
            let Some(child_stamp) = start(pid) else {
                continue;
            };
            if child_stamp < stamp {
                continue;
            }
            if parent == root
                && let Some(bound) = exited
                && child_stamp > bound
            {
                continue;
            }
            candidates.push((pid, child_stamp));
            pending.push((pid, child_stamp));
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    // A PID might have changed hands between the snapshot and the first stamp read. Revalidate
    // each link, in parent traversal order, around a second snapshot: a rejected link rejects
    // its subtree.
    let Some(current) = confirm() else {
        return Vec::new();
    };
    let mut descendants: Vec<(u32, u64)> = Vec::new();
    for &(pid, stamp) in &candidates {
        let Some(&parent) = parents.get(&pid) else {
            continue;
        };
        if parent != root && !descendants.iter().any(|&(existing, _)| existing == parent) {
            continue;
        }
        if current.get(&pid).copied() == Some(parent) && start(pid) == Some(stamp) {
            descendants.push((pid, stamp));
        }
    }
    descendants
}

/// The tree captured before the EOF grace, so a parked child's descendants can be reaped even
/// when the root exits before the forced kill runs.
pub struct ParkTree {
    #[cfg(target_os = "windows")]
    root: u32,
    #[cfg(target_os = "windows")]
    born: u64,
    owned: Vec<(u32, u64)>,
    #[cfg(target_os = "windows")]
    observer: Option<WindowsExitObserver>,
}

impl ParkTree {
    /// Descendants still owned by this tree after the root exited, including children a final
    /// writer started while handling EOF.
    pub fn survivors(&mut self) -> Vec<(u32, u64)> {
        #[cfg(target_os = "windows")]
        {
            if let Some(observer) = &self.observer {
                let exited = observer.after_exit();
                if let Some(bound) = exited
                    && bound != 0
                    && let Some(after) = read_parent_pids()
                    && !after.contains_key(&self.root)
                {
                    let late = park_descendants(
                        self.root,
                        self.born,
                        &after,
                        read_process_start_time,
                        &|| read_parent_pids(),
                        Some(bound),
                    );
                    for (pid, stamp) in late {
                        if !self.owned.iter().any(|&(existing, _)| existing == pid) {
                            self.owned.push((pid, stamp));
                        }
                    }
                }
            }
        }
        // Reverse traversal order so descendants are reaped before their parents.
        self.owned.iter().rev().copied().collect()
    }

    /// Release the retained root process handle, if any.
    pub fn close(&mut self) {
        #[cfg(target_os = "windows")]
        {
            if let Some(observer) = &mut self.observer {
                observer.close();
            }
            self.observer = None;
        }
    }

    /// Take the retained root observer out of this tree, leaving it to be closed by the caller.
    pub fn take_observer(
        &mut self,
    ) -> Option<crate::platform::native_process::WindowsExitObserver> {
        #[cfg(target_os = "windows")]
        {
            self.observer.take()
        }
        #[cfg(not(target_os = "windows"))]
        {
            None
        }
    }
}

impl Drop for ParkTree {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        {
            if let Some(observer) = &mut self.observer {
                observer.close();
            }
        }
    }
}

/// Captures the owned subtree under `pid` before EOF is sent, or `None` when it cannot be proven.
pub fn capture_park_tree(pid: u32) -> Option<ParkTree> {
    let born = read_process_start_time(pid)?;
    let before = read_parent_pids()?;
    if before.get(&pid).copied() != Some(std::process::id()) {
        return None;
    }
    let owned = park_descendants(
        pid,
        born,
        &before,
        read_process_start_time,
        &|| read_parent_pids(),
        None,
    );
    if read_process_start_time(pid) != Some(born) {
        return None;
    }
    #[cfg(target_os = "windows")]
    {
        let observer = observe_windows_exit(pid, born);
        Some(ParkTree {
            root: pid,
            born,
            owned,
            observer,
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        Some(ParkTree { owned })
    }
}

/// Ends every owned parked descendant and waits for their exit within `remaining`.
pub fn reap_parked_descendants(owned: &[(u32, u64)], remaining: Duration) -> std::io::Result<()> {
    for &(pid, born) in owned {
        if read_process_start_time(pid) == Some(born) {
            end_windows_descendant(pid, born);
        }
    }
    if owned.is_empty() {
        return Ok(());
    }
    let alive = || {
        owned
            .iter()
            .any(|&(pid, born)| read_process_start_time(pid) == Some(born))
    };
    let deadline = Instant::now() + remaining;
    while alive() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if alive() {
        return Err(std::io::Error::other(
            "An owned RPC descendant survived cooperative exit",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::BTreeMap;

    #[test]
    fn missing_snapshot_returns_empty() {
        let root = 1_000_000u32;
        let parents = BTreeMap::from([(root + 1, root)]);
        let selected = park_descendants(root, 1, &parents, |_| Some(2), || None, None);
        assert!(selected.is_empty());
    }

    #[test]
    fn eof_cooperating_root_filters_late_child() {
        let root = 1_000_000u32;
        let parents = BTreeMap::from([(root + 1, root), (root + 2, root), (root + 3, root + 2)]);
        let selected = park_descendants(
            root,
            1,
            &parents,
            |pid| {
                if pid == root + 1 { Some(3) } else { Some(7) }
            },
            || Some(parents.clone()),
            Some(5),
        );
        assert_eq!(selected, vec![(root + 1, 3)]);
    }

    #[test]
    fn unrelated_sibling_is_not_captured() {
        let root = 1_000_000u32;
        let sibling_parent = 2_000_000u32;
        let parents = BTreeMap::from([(root + 1, root), (sibling_parent, std::process::id())]);
        let selected = park_descendants(
            root,
            1,
            &parents,
            |_| Some(2),
            || Some(parents.clone()),
            None,
        );
        assert_eq!(selected, vec![(root + 1, 2)]);
    }

    #[test]
    fn descendant_with_smaller_pid_than_parent_is_accepted() {
        let root = 1_000_000u32;
        let parent_pid = root + 100; // numerically larger
        let child_pid = root + 1; // numerically smaller than parent
        let parents = BTreeMap::from([(parent_pid, root), (child_pid, parent_pid)]);
        let stamps = BTreeMap::from([(parent_pid, 10u64), (child_pid, 11u64)]);
        let selected = park_descendants(
            root,
            9,
            &parents,
            |pid| stamps.get(&pid).copied(),
            || Some(parents.clone()),
            None,
        );
        assert_eq!(selected, vec![(parent_pid, 10), (child_pid, 11)]);
    }

    #[test]
    fn reused_or_unreadable_branches_are_rejected() {
        let root = 1_000_000u32;
        let child = root + 1;
        let parents = BTreeMap::from([
            (child, root),
            (child + 1, child),
            (child + 2, root),
            (child + 3, child + 2),
            (child + 4, root),
            (child + 5, child + 4),
        ]);
        let stamps = BTreeMap::from([
            (child, 10u64),
            (child + 1, 11u64),
            (child + 2, 9u64), // stale: less than root born
            (child + 5, 13u64),
        ]);
        let selected = park_descendants(
            root,
            10,
            &parents,
            |pid| stamps.get(&pid).copied(),
            || Some(parents.clone()),
            None,
        );
        assert_eq!(selected, vec![(child, 10), (child + 1, 11)]);
    }

    #[test]
    fn changed_edge_or_stamp_between_samples_rejects() {
        let root = 1_000_000u32;
        let before = BTreeMap::from([(root + 1, root), (root + 2, root + 1), (root + 3, root)]);
        let after = {
            let mut m = before.clone();
            m.insert(root + 1, root + 4);
            m
        };
        let replaced = Cell::new(false);
        let selected = park_descendants(
            root,
            1,
            &before,
            |pid| {
                if pid == root + 3 && replaced.get() {
                    Some(7)
                } else {
                    Some(3)
                }
            },
            || {
                replaced.set(true);
                Some(after.clone())
            },
            None,
        );
        assert!(selected.is_empty());
    }
}
