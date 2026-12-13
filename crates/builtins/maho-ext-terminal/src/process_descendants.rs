//! Port of senpi `packages/pty/src/process-descendants.ts` (senpi#7863).
//!
//! A stop must reach the whole command tree, not only its process group: a child that left the group (`setsid`, a
//! daemon, `timeout` calling setpgid) is still found through its parent chain. The snapshot is taken while the root is
//! alive and unreaped — once a parent dies its children are reparented and the chain is gone, and once the root is
//! reaped its pid may name a stranger — and a pid from an older snapshot is signalled again only while the fresh table
//! still shows the same start instant, so a reused pid is never hit.

use std::collections::BTreeMap;
// Only the `ps` fallback below waits on a clock; the Linux table read has no deadline of its own.
#[cfg(not(target_os = "linux"))]
use std::time::{Duration, Instant};

/// Upper bound on one process-table read. Past it the caller signals the process group alone, as before senpi#7863: a
/// stop must never wait on a slow `ps` or a huge `/proc`.
pub const DESCENDANT_SNAPSHOT_TIMEOUT_MS: u64 = 1500;

/// One process and its parent, with the start instant that makes its pid an identity rather than a number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessRow {
    pub ppid: u32,
    /// The start instant as the OS reports it (Linux clock ticks since boot, `ps lstart` elsewhere).
    pub start: String,
}

pub type ProcessTable = BTreeMap<u32, ProcessRow>;

/// Every process below `root_pid` at one instant, keyed by pid with its start instant.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DescendantSnapshot {
    pub pids: BTreeMap<u32, String>,
}

/// The whole process table, or `None` when it cannot be read within `timeout_ms`.
pub fn read_process_table(timeout_ms: u64) -> Option<ProcessTable> {
    #[cfg(target_os = "linux")]
    {
        let _ = timeout_ms;
        read_linux_table().ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        read_ps_table(timeout_ms)
    }
}

#[cfg(target_os = "linux")]
fn read_linux_table() -> std::io::Result<ProcessTable> {
    let mut table = ProcessTable::new();
    for entry in std::fs::read_dir("/proc")? {
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        // Exited between readdir and read.
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // comm (field 2) may hold spaces and parens; the fields after its closing paren start at state (field 3).
        let Some(after_comm) = stat.rsplit_once(')').map(|(_, rest)| rest) else {
            continue;
        };
        let fields: Vec<&str> = after_comm.split_whitespace().collect();
        let (Some(ppid), Some(start)) = (
            fields.get(1).and_then(|ppid| ppid.parse::<u32>().ok()),
            fields.get(19),
        ) else {
            continue;
        };
        table.insert(
            pid,
            ProcessRow {
                ppid,
                start: (*start).to_owned(),
            },
        );
    }
    Ok(table)
}

#[cfg(not(target_os = "linux"))]
fn read_ps_table(timeout_ms: u64) -> Option<ProcessTable> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,lstart="])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while child.try_wait().ok()?.is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut table = ProcessTable::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(pid), Some(ppid)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(pid), Ok(ppid)) = (pid.parse::<u32>(), ppid.parse::<u32>()) else {
            continue;
        };
        let start = parts.collect::<Vec<_>>().join(" ");
        table.insert(pid, ProcessRow { ppid, start });
    }
    Some(table)
}

/// Snapshot the descendants of a live `root_pid`; `None` when the table read failed or ran past `timeout_ms`.
pub fn snapshot_descendants(root_pid: u32, timeout_ms: u64) -> Option<DescendantSnapshot> {
    snapshot_descendants_in(&read_process_table(timeout_ms)?, root_pid)
}

/// [`snapshot_descendants`] against a table the caller already read.
pub fn snapshot_descendants_in(table: &ProcessTable, root_pid: u32) -> Option<DescendantSnapshot> {
    let mut children: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for (pid, row) in table {
        children.entry(row.ppid).or_default().push(*pid);
    }
    let mut pids = BTreeMap::new();
    let mut queue = vec![root_pid];
    while let Some(parent) = queue.pop() {
        for pid in children.get(&parent).into_iter().flatten() {
            if *pid == root_pid || pids.contains_key(pid) {
                continue;
            }
            let Some(row) = table.get(pid) else {
                continue;
            };
            pids.insert(*pid, row.start.clone());
            queue.push(*pid);
        }
    }
    Some(DescendantSnapshot { pids })
}

fn signal_pid(pid: u32, signal: &str) {
    #[cfg(unix)]
    {
        use nix::sys::signal::{Signal, kill};
        use nix::unistd::Pid;
        let signal = match signal {
            "SIGKILL" => Signal::SIGKILL,
            "SIGINT" => Signal::SIGINT,
            _ => Signal::SIGTERM,
        };
        // ESRCH: it exited since the snapshot.
        let _ = kill(Pid::from_raw(pid as i32), signal);
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, signal);
    }
}

/// Signal every pid of a snapshot taken just now (no wait between the read and this call).
pub fn signal_descendants(snapshot: &DescendantSnapshot, signal: &str) {
    for pid in snapshot.pids.keys() {
        signal_pid(*pid, signal);
    }
}

/// Signal the pids of an older snapshot that are still the same processes: a fresh table read must show each pid with
/// the start instant it had in the snapshot, so a reused pid is never hit. An unreadable table signals nothing.
pub fn signal_surviving_descendants(snapshot: &DescendantSnapshot, signal: &str, timeout_ms: u64) {
    if snapshot.pids.is_empty() {
        return;
    }
    let Some(table) = read_process_table(timeout_ms) else {
        return;
    };
    for (pid, start) in &snapshot.pids {
        if table.get(pid).is_some_and(|row| row.start == *start) {
            signal_pid(*pid, signal);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(rows: &[(u32, u32, &str)]) -> ProcessTable {
        rows.iter()
            .map(|(pid, ppid, start)| {
                (
                    *pid,
                    ProcessRow {
                        ppid: *ppid,
                        start: (*start).to_owned(),
                    },
                )
            })
            .collect()
    }

    #[test]
    fn descendants_are_found_through_the_parent_chain_not_the_process_group() {
        // 100 is the shell; 200 left the group but still names 100 as its parent; 300 is a grandchild.
        let table = table(&[
            (1, 0, "1"),
            (100, 1, "10"),
            (200, 100, "20"),
            (300, 200, "30"),
            (400, 1, "40"),
        ]);
        let snapshot = snapshot_descendants_in(&table, 100).expect("snapshot");
        assert_eq!(
            snapshot.pids.keys().copied().collect::<Vec<_>>(),
            [200, 300]
        );
        assert_eq!(snapshot.pids.get(&200).map(String::as_str), Some("20"));
    }

    #[test]
    fn a_pid_that_names_itself_a_child_of_the_root_is_never_signalled_twice() {
        let table = table(&[(100, 100, "10")]);
        let snapshot = snapshot_descendants_in(&table, 100).expect("snapshot");
        assert!(snapshot.pids.is_empty());
    }

    #[test]
    fn the_live_table_lists_this_process() {
        let table = read_process_table(DESCENDANT_SNAPSHOT_TIMEOUT_MS).expect("this host's table");
        assert!(table.contains_key(&std::process::id()));
    }
}
