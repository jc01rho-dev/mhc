//! Owned descendants of a parked RPC child (`runners/rpc/park-descendants.ts`).
//!
//! Windows leaves the creator PID on an orphan, and the same PID may already name another
//! process, so every parent edge is proven by a start stamp read and revalidated around a second
//! snapshot before it is accepted.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::platform::native_process::{
    end_windows_descendant, read_parent_pids, read_process_start_time,
};

/// Descendants of `root` (start stamp `born`) whose parent edges hold in both snapshots.
pub fn park_descendants(
    root: u32,
    born: u64,
    parents: &BTreeMap<u32, u32>,
    confirm: &dyn Fn() -> Option<BTreeMap<u32, u32>>,
) -> Vec<(u32, u64)> {
    let mut candidates: BTreeMap<u32, u64> = BTreeMap::new();
    let mut pending: Vec<(u32, u64)> = vec![(root, born)];
    let mut index = 0;
    while let Some(&(parent, stamp)) = pending.get(index) {
        index += 1;
        for (&pid, &ppid) in parents {
            if ppid != parent
                || pid == root
                || pid == std::process::id()
                || pid == 0
                || candidates.contains_key(&pid)
            {
                continue;
            }
            let Some(child_stamp) = read_process_start_time(pid) else {
                continue;
            };
            if child_stamp < stamp {
                continue;
            }
            candidates.insert(pid, child_stamp);
            pending.push((pid, child_stamp));
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    // A PID might have changed hands between the snapshot and the first stamp read. Revalidate
    // each link, in parent order, around a second snapshot: a rejected link rejects its subtree.
    let Some(current) = confirm() else {
        return Vec::new();
    };
    let mut descendants: BTreeMap<u32, u64> = BTreeMap::new();
    for (&pid, &stamp) in &candidates {
        let Some(&parent) = parents.get(&pid) else {
            continue;
        };
        if parent != root && !descendants.contains_key(&parent) {
            continue;
        }
        if current.get(&pid).copied() == Some(parent) && read_process_start_time(pid) == Some(stamp)
        {
            descendants.insert(pid, stamp);
        }
    }
    descendants.into_iter().collect()
}

/// The tree captured before the EOF grace, so a parked child's descendants can be reaped even
/// when the root exits before the forced kill runs.
pub struct ParkTree {
    root: u32,
    born: u64,
    owned: BTreeMap<u32, u64>,
}

impl ParkTree {
    /// Descendants still owned by this tree after the root exited, including children a final
    /// writer started while handling EOF.
    pub fn survivors(&mut self) -> Vec<(u32, u64)> {
        if read_process_start_time(self.root) != Some(self.born)
            && let Some(after) = read_parent_pids()
            && !after.contains_key(&self.root)
        {
            for (pid, stamp) in
                park_descendants(self.root, self.born, &after, &|| read_parent_pids())
            {
                self.owned.entry(pid).or_insert(stamp);
            }
        }
        self.owned
            .iter()
            .rev()
            .map(|(&pid, &stamp)| (pid, stamp))
            .collect()
    }
}

/// Captures the owned subtree under `pid` before EOF is sent, or `None` when it cannot be proven.
pub fn capture_park_tree(pid: u32) -> Option<ParkTree> {
    let born = read_process_start_time(pid)?;
    let before = read_parent_pids()?;
    if before.get(&pid).copied() != Some(std::process::id()) {
        return None;
    }
    let owned = park_descendants(pid, born, &before, &|| read_parent_pids());
    if read_process_start_time(pid) != Some(born) {
        return None;
    }
    Some(ParkTree {
        root: pid,
        born,
        owned: owned.into_iter().collect(),
    })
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
