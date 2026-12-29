//! Port of senpi `packages/pty/src/process-descendants.ts` (senpi#7863, c8f39c79eb).
//!
//! A stop must reach the whole command tree, not only its process group: a child that left the group (`setsid`, a
//! daemon, `timeout` calling setpgid) is still found through its parent chain. The snapshot is taken while the root is
//! alive and unreaped — once a parent dies its children are reparented and the chain is gone, and once the root is
//! reaped its pid may name a stranger — and a pid from an older snapshot is signalled again only while the fresh table
//! still shows the same start instant, so a reused pid is never hit.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Upper bound on one process-table read. Past it the caller signals the process group alone, as before senpi#7863: a
/// stop must never wait on a slow `ps` or a huge `/proc`.
pub const DESCENDANT_SNAPSHOT_TIMEOUT_MS: u64 = 1500;

/// One process and its parent, with the start instant that makes its pid an identity rather than a number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessRow {
    pub ppid: u32,
    /// Start instant as a comparable number (Linux: clock ticks since boot; elsewhere: `ps` lstart as epoch ms),
    /// or `None` when it could not be read. pid + start is identity; an unknown start never matches.
    pub start: Option<u64>,
}

pub type ProcessTable = BTreeMap<u32, ProcessRow>;

/// Every process below `root_pid` at one instant, keyed by pid with its start instant.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DescendantSnapshot {
    pub pids: BTreeMap<u32, u64>,
}

/// The whole process table, or `None` when it cannot be read within `timeout_ms`.
pub fn read_process_table(timeout_ms: u64) -> Option<ProcessTable> {
    #[cfg(target_os = "linux")]
    {
        read_linux_table(timeout_ms)
    }
    #[cfg(not(target_os = "linux"))]
    {
        read_ps_table(timeout_ms)
    }
}

#[cfg(target_os = "linux")]
fn read_linux_table(timeout_ms: u64) -> Option<ProcessTable> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    if Instant::now() >= deadline {
        return None;
    }
    let mut table = ProcessTable::new();
    let entries = std::fs::read_dir("/proc").ok()?;
    for entry in entries {
        if Instant::now() >= deadline {
            return None;
        }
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
        let Some(ppid) = fields.get(1).and_then(|ppid| ppid.parse::<u32>().ok()) else {
            continue;
        };
        let start = fields.get(19).and_then(|start| start.parse::<u64>().ok());
        table.insert(pid, ProcessRow { ppid, start });
    }
    Some(table)
}

#[cfg(not(target_os = "linux"))]
fn read_ps_table(timeout_ms: u64) -> Option<ProcessTable> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,lstart="])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Drain stdout concurrently so a large process table cannot block `ps` on a full pipe buffer.
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    };
    let stdout = reader.join().ok()?;
    if !status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&stdout);
    let mut table = ProcessTable::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(pid), Some(ppid)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(pid), Ok(ppid)) = (pid.parse::<u32>(), ppid.parse::<u32>()) else {
            continue;
        };
        let start_text = parts.collect::<Vec<_>>().join(" ");
        let start = parse_lstart_epoch_ms(&start_text);
        table.insert(pid, ProcessRow { ppid, start });
    }
    Some(table)
}

/// Parse `ps lstart` (C locale, e.g. `Mon Nov 30 12:18:26 2026`) to epoch milliseconds.
#[cfg(not(target_os = "linux"))]
fn parse_lstart_epoch_ms(text: &str) -> Option<u64> {
    // Format: "Dow Mon DD HH:MM:SS YYYY"
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.len() != 5 {
        return None;
    }
    let month = match parts[1] {
        "Jan" => 1u32,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let day: u32 = parts[2].parse().ok()?;
    let mut time = parts[3].split(':');
    let hour: u32 = time.next()?.parse().ok()?;
    let minute: u32 = time.next()?.parse().ok()?;
    let second: u32 = time.next()?.parse().ok()?;
    let year: i32 = parts[4].parse().ok()?;
    // Days before each month (non-leap).
    const DAYS_BEFORE: [u32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let mut yday = DAYS_BEFORE[(month - 1) as usize] + day - 1;
    if is_leap && month > 2 {
        yday += 1;
    }
    // Days from 1970-01-01 to year-01-01.
    let mut days: i64 = 0;
    let mut y = 1970i32;
    while y < year {
        days += if (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0) {
            366
        } else {
            365
        };
        y += 1;
    }
    while y > year {
        y -= 1;
        days -= if (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0) {
            366
        } else {
            365
        };
    }
    days += i64::from(yday);
    let secs = days * 86_400 + i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second);
    if secs < 0 {
        return None;
    }
    Some((secs as u64) * 1000)
}

/// pid 1, this process and every ancestor of it: never a target, whatever ppid the table claims for them.
fn protected_pids(table: &ProcessTable) -> std::collections::BTreeSet<u32> {
    let mut protected = std::collections::BTreeSet::from([1_u32, std::process::id()]);
    let mut pid = table.get(&std::process::id()).map(|row| row.ppid);
    while let Some(ppid) = pid {
        if !protected.insert(ppid) {
            break;
        }
        pid = table.get(&ppid).map(|row| row.ppid);
    }
    protected
}

/// Snapshot the descendants of a live `root_pid`; `None` when the table read failed, ran past `timeout_ms`, or has no
/// start instant for the root. A row is a descendant only when it is not protected (pid 1, this process, its
/// ancestors) and started no earlier than the root: a "child" older than its root is a reused pid, and its subtree is
/// skipped with it. A row with an unknown start instant is skipped the same way.
pub fn snapshot_descendants(root_pid: u32, timeout_ms: u64) -> Option<DescendantSnapshot> {
    snapshot_descendants_in(&read_process_table(timeout_ms)?, root_pid)
}

/// [`snapshot_descendants`] against a table the caller already read.
pub fn snapshot_descendants_in(table: &ProcessTable, root_pid: u32) -> Option<DescendantSnapshot> {
    let root_start = table.get(&root_pid)?.start?;
    let excluded = protected_pids(table);
    let mut children: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for (pid, row) in table {
        children.entry(row.ppid).or_default().push(*pid);
    }
    let mut pids = BTreeMap::new();
    let mut queue = vec![root_pid];
    while let Some(parent) = queue.pop() {
        for pid in children.get(&parent).into_iter().flatten() {
            let Some(row) = table.get(pid) else {
                continue;
            };
            let Some(start) = row.start else {
                continue;
            };
            if start < root_start
                || excluded.contains(pid)
                || *pid == root_pid
                || pids.contains_key(pid)
            {
                continue;
            }
            pids.insert(*pid, start);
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
            "SIGSTOP" => Signal::SIGSTOP,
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

/// Filter `snapshot` to the pids that still appear in `table` with the exact same start instant,
/// so a reused pid is never matched and surviving reparented children stay tracked.
pub fn filter_surviving_descendants(
    table: &ProcessTable,
    snapshot: &DescendantSnapshot,
) -> DescendantSnapshot {
    let mut survivors = BTreeMap::new();
    for (&pid, &start) in &snapshot.pids {
        if table.get(&pid).is_some_and(|row| row.start == Some(start)) {
            survivors.insert(pid, start);
        }
    }
    DescendantSnapshot { pids: survivors }
}

/// Signal the pids of `snapshot` that still appear in `table` with the exact same start instant,
/// returning the surviving subset (so a reused pid is never hit and surviving reparented children stay tracked).
pub fn signal_surviving_descendants_in(
    table: &ProcessTable,
    snapshot: &DescendantSnapshot,
    signal: &str,
) -> DescendantSnapshot {
    let survivors = filter_surviving_descendants(table, snapshot);
    signal_descendants(&survivors, signal);
    survivors
}

/// Signal the pids of an older snapshot that are still the same processes: a fresh table read must show each pid with
/// the start instant it had in the snapshot, so a reused pid is never hit. Returns `true` when the table was read
/// (or `snapshot` was empty) and `false` when the table could not be read so callers can retain `snapshot`.
pub fn signal_surviving_descendants(
    snapshot: &DescendantSnapshot,
    signal: &str,
    timeout_ms: u64,
) -> bool {
    if snapshot.pids.is_empty() {
        return true;
    }
    let Some(table) = read_process_table(timeout_ms) else {
        return false;
    };
    let _ = signal_surviving_descendants_in(&table, snapshot, signal);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(rows: &[(u32, u32, Option<u64>)]) -> ProcessTable {
        rows.iter()
            .map(|(pid, ppid, start)| {
                (
                    *pid,
                    ProcessRow {
                        ppid: *ppid,
                        start: *start,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn descendants_are_found_through_the_parent_chain_not_the_process_group() {
        // 100 is the shell; 200 left the group but still names 100 as its parent; 300 is a grandchild.
        let table = table(&[
            (1, 0, Some(1)),
            (100, 1, Some(10)),
            (200, 100, Some(20)),
            (300, 200, Some(30)),
            (400, 1, Some(40)),
        ]);
        let snapshot = snapshot_descendants_in(&table, 100).expect("snapshot");
        assert_eq!(
            snapshot.pids.keys().copied().collect::<Vec<_>>(),
            [200, 300]
        );
        assert_eq!(snapshot.pids.get(&200).copied(), Some(20));
    }

    #[test]
    fn a_pid_that_names_itself_a_child_of_the_root_is_never_signalled_twice() {
        let table = table(&[(100, 100, Some(10))]);
        let snapshot = snapshot_descendants_in(&table, 100).expect("snapshot");
        assert!(snapshot.pids.is_empty());
    }

    #[test]
    fn protected_pids_and_older_or_unknown_rows_are_excluded() {
        let self_pid = std::process::id();
        let table = table(&[
            (100, 1, Some(500)),
            (101, 100, Some(600)),
            (102, 101, Some(700)),
            (103, 100, Some(400)), // older than root -> reused pid, skip with subtree
            (104, 103, Some(800)),
            (105, 100, None), // unknown start
            (1, 100, Some(900)),
            (self_pid, 100, Some(950)),
        ]);
        let snapshot = snapshot_descendants_in(&table, 100).expect("snapshot");
        assert_eq!(
            snapshot.pids.keys().copied().collect::<Vec<_>>(),
            [101, 102]
        );
    }

    #[test]
    fn missing_root_start_means_no_snapshot() {
        let table = table(&[(101, 100, Some(600))]);
        assert!(snapshot_descendants_in(&table, 100).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn the_live_table_lists_this_process() {
        let table = read_process_table(DESCENDANT_SNAPSHOT_TIMEOUT_MS).expect("this host's table");
        assert!(table.contains_key(&std::process::id()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn zero_timeout_bounds_linux_table_read() {
        assert!(read_process_table(0).is_none());
    }

    #[test]
    fn surviving_snapshot_retains_only_matching_start_instants() {
        let old = DescendantSnapshot {
            pids: BTreeMap::from([(999_991, 100), (999_992, 200), (999_993, 300)]),
        };
        let fresh = table(&[
            (999_991, 1, Some(100)), // still the same process
            (999_992, 1, Some(999)), // reused pid with different start
                                     // 999_993 exited
        ]);
        let survivors = filter_surviving_descendants(&fresh, &old);
        assert_eq!(survivors.pids, BTreeMap::from([(999_991, 100)]));
    }
}
