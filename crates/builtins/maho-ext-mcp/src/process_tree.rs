#[cfg(any(windows, test))]
use maho_agent::harness::env::windows_process_probe::{ProcessRow, tree_kill_plan};
use maho_support::process_probe::KnownProcess;
#[cfg(target_os = "linux")]
use std::collections::BTreeMap;
#[cfg(all(unix, not(target_os = "linux")))]
use std::collections::BTreeSet;
use std::time::Duration;
#[cfg(all(unix, not(target_os = "linux")))]
use tokio::process::Command;

/// An unanswered `pgrep` reads as "no children" and orphans them, so it gets time to start on a
/// loaded machine.
#[cfg(all(unix, not(target_os = "linux")))]
const PGREP_TIMEOUT_MS: u64 = 5_000;

/// `root` and its descendants, parents first, from one scan of `/proc`; minimal images have no `pgrep`.
#[cfg(target_os = "linux")]
pub async fn collect_process_tree(root: u32) -> Vec<u32> {
    let mut children: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        // A process that exited since the listing has no stat file any more.
        if let Ok(stat) = std::fs::read(entry.path().join("stat"))
            && let Some(parent) = parent_pid(&stat)
        {
            children.entry(parent).or_default().push(pid);
        }
    }
    let mut tree = vec![root];
    let mut index = 0;
    while index < tree.len() {
        tree.extend(children.remove(&tree[index]).unwrap_or_default());
        index += 1;
    }
    tree
}

/// The parent in a `/proc/<pid>/stat` line, whose process name may be any bytes.
#[cfg(target_os = "linux")]
fn parent_pid(stat: &[u8]) -> Option<u32> {
    maho_tools::kernel_process_identity::parse_linux_stat(&String::from_utf8_lossy(stat), "")
        .map(|identity| identity.ppid)
}

#[cfg(all(unix, not(target_os = "linux")))]
pub async fn collect_process_tree(root: u32) -> Vec<u32> {
    let mut seen = BTreeSet::new();
    let mut queue = vec![root];
    let mut index = 0;
    // One deadline for the whole walk: a per-query budget would let a loaded machine stretch the
    // collection to the process count times the wait.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(PGREP_TIMEOUT_MS);
    while index < queue.len() {
        let pid = queue[index];
        index += 1;
        if !seen.insert(pid) {
            continue;
        }
        let output = tokio::time::timeout_at(
            deadline,
            Command::new("pgrep")
                .args(["-P", &pid.to_string(), "."])
                .kill_on_drop(true)
                .output(),
        )
        .await;
        if let Ok(Ok(output)) = output
            && output.status.success()
        {
            for child in String::from_utf8_lossy(&output.stdout)
                .split_whitespace()
                .filter_map(|s| s.parse::<u32>().ok())
                .filter(|pid| *pid > 0)
            {
                if !seen.contains(&child) {
                    queue.push(child);
                }
            }
        }
    }
    queue.into_iter().fold(Vec::new(), |mut result, pid| {
        if !result.contains(&pid) {
            result.push(pid);
        }
        result
    })
}

#[cfg(windows)]
pub async fn collect_process_tree(root: u32) -> Vec<u32> {
    maho_agent::harness::env::windows_process_probe::process_tree(root)
}

#[cfg(not(any(unix, windows)))]
pub async fn collect_process_tree(root: u32) -> Vec<u32> {
    vec![root]
}

pub async fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        i32::try_from(pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
            .is_some_and(|pid| match rustix::process::test_kill_process(pid) {
                Ok(()) => true,
                Err(error) => error == rustix::io::Errno::PERM,
            })
    }
    #[cfg(windows)]
    {
        maho_agent::harness::env::windows_process_probe::is_process_alive(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// Returns when none of `known` runs any more, at the latest after `timeout`.
async fn wait_for_dead(known: &[KnownProcess], timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline && known.iter().any(KnownProcess::is_running) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// The processes below `root`, parents first. The listing has bare pids, so each one counts only if
/// its parent, read after its start time, is a process of the tree that still runs.
#[cfg(unix)]
async fn known_below(root: &KnownProcess) -> Vec<KnownProcess> {
    let mut tree = vec![root.clone()];
    for pid in collect_process_tree(root.pid).await.into_iter().skip(1) {
        let Some(process) = KnownProcess::find(pid) else {
            continue;
        };
        let Some(identity) = maho_tools::kernel_process_identity::read_kernel_process_identity(pid)
        else {
            continue;
        };
        if tree
            .iter()
            .any(|parent| parent.pid == identity.ppid && parent.is_running())
        {
            tree.push(process);
        }
    }
    tree.split_off(1)
}

/// Signals what still runs of `known`, children first.
#[cfg(unix)]
fn signal_known(known: &[KnownProcess], signal: rustix::process::Signal) {
    for process in known.iter().rev() {
        let target = i32::try_from(process.pid)
            .ok()
            .filter(|pid| *pid > 1)
            .and_then(rustix::process::Pid::from_raw);
        if let Some(pid) = target
            && process.is_running()
        {
            // A process that refuses the signal, such as one of another user, does not keep the others.
            let _ = rustix::process::kill_process(pid, signal);
        }
    }
}

/// Ends `root` and its descendants: with SIGTERM first, and what is left after `term_wait` with
/// SIGKILL. A process that got one of their pids meanwhile is spared.
#[cfg(unix)]
pub async fn reap_process_tree(root: &KnownProcess, term_wait: Duration, kill_wait: Duration) {
    if !root.is_running() {
        return;
    }
    let mut known = vec![root.clone()];
    known.extend(known_below(root).await);
    signal_known(&known, rustix::process::Signal::TERM);
    wait_for_dead(&known, term_wait).await;
    for process in known_below(root).await {
        if !known.contains(&process) {
            known.push(process);
        }
    }
    signal_known(&known, rustix::process::Signal::KILL);
    wait_for_dead(&known, kill_wait).await;
}

/// Ends `root` and its descendants. A process that got one of their pids meanwhile is spared.
#[cfg(windows)]
pub async fn reap_process_tree(root: &KnownProcess, _term_wait: Duration, kill_wait: Duration) {
    let rows = maho_agent::harness::env::windows_process_probe::process_rows();
    end_planned(&planned(&rows, root, std::process::id()), kill_wait).await;
}

/// What `tree_kill_plan` lets the reap of `root` end, as the processes that `rows` recorded; nothing
/// when `rows` has another process at the pid of `root`.
#[cfg(any(windows, test))]
fn planned(rows: &[ProcessRow], root: &KnownProcess, self_pid: u32) -> Vec<KnownProcess> {
    let recorded = |pid: u32| rows.iter().find(|row| row.pid == pid)?.known();
    if recorded(root.pid).as_ref() != Some(root) {
        return Vec::new();
    }
    // Only the planned processes may be killed. Re-deriving the tree here would bypass the
    // protected-image and self-ancestor refusals the plan just decided.
    tree_kill_plan(rows, root.pid, self_pid)
        .kill
        .into_iter()
        .filter_map(recorded)
        .collect()
}

#[cfg(windows)]
async fn end_planned(known: &[KnownProcess], kill_wait: Duration) {
    for _attempt in 0..2 {
        for process in known.iter().rev() {
            // An exited process is skipped, a refusal is tried once more.
            let _ = maho_agent::harness::env::windows_process_probe::terminate_known(process);
        }
        wait_for_dead(known, kill_wait).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: Duration = Duration::from_secs(1);

    /// A child that ends by itself, with success, when its input closes.
    fn waiting_child() -> tokio::process::Child {
        tokio::process::Command::new(if cfg!(windows) { "sort" } else { "cat" })
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    /// The process that had the pid of `child` before it.
    fn predecessor(child: &tokio::process::Child) -> KnownProcess {
        let mut process = KnownProcess::find(child.id().unwrap()).unwrap();
        process.start.insert(0, '9');
        process
    }

    async fn assert_unharmed(mut child: tokio::process::Child) {
        drop(child.stdin.take());
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(status.success(), "{status}");
    }

    #[tokio::test]
    async fn the_reap_spares_a_process_that_reused_the_pid_of_the_root() {
        let child = waiting_child();
        reap_process_tree(&predecessor(&child), WAIT, WAIT).await;
        assert_unharmed(child).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_signal_spares_a_process_that_reused_a_known_pid() {
        let mut ended = waiting_child();
        let reused = waiting_child();
        let known = KnownProcess::find(ended.id().unwrap()).unwrap();
        signal_known(
            &[known, predecessor(&reused)],
            rustix::process::Signal::KILL,
        );
        let status = tokio::time::timeout(Duration::from_secs(5), ended.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(!status.success(), "{status}");
        assert_unharmed(reused).await;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn the_kill_spares_a_process_that_reused_a_planned_pid() {
        let mut ended = waiting_child();
        let reused = waiting_child();
        let known = KnownProcess::find(ended.id().unwrap()).unwrap();
        end_planned(&[known, predecessor(&reused)], WAIT).await;
        let status = tokio::time::timeout(Duration::from_secs(5), ended.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(!status.success(), "{status}");
        assert_unharmed(reused).await;
    }

    #[test]
    fn the_plan_keeps_the_start_of_each_process_and_refuses_another_root() {
        let row = |pid, parent_pid, created_at| ProcessRow {
            pid,
            parent_pid,
            created_at,
            name: "node.exe".into(),
        };
        let known = |pid, start: &str| KnownProcess {
            pid,
            start: start.into(),
        };
        let rows = [row(8, 4, 1_000), row(12, 8, 2_005), row(16, 12, 3_000)];
        assert_eq!(
            planned(&rows, &known(8, "1000"), 99),
            [known(8, "1000"), known(12, "2000"), known(16, "3000")]
        );
        assert!(planned(&rows, &known(8, "990"), 99).is_empty());
        assert!(planned(&rows, &known(20, "1000"), 99).is_empty());
        // Nobody can tell a process with an unreadable start from its successor.
        assert!(planned(&[row(8, 4, 0)], &known(8, "0"), 99).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parent_pid_is_read_after_the_last_parenthesis_of_the_name() {
        let fields = "S 41 7 7 0 -1 4194304 1 0 0 0 0 0 0 0 20 0 1 0 12345 0 0";
        assert_eq!(
            parent_pid(format!("42 (a) (b) {fields}").as_bytes()),
            Some(41)
        );
        let mut not_utf8 = b"42 (\xff) R 9) ".to_vec();
        not_utf8.extend_from_slice(fields.as_bytes());
        assert_eq!(parent_pid(&not_utf8), Some(41));
        assert_eq!(parent_pid(b"42 (truncated"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_scan_finds_grandchildren_and_the_reap_ends_them() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
        let mut root = tokio::process::Command::new("sh")
            .args(["-c", "sh -c 'sleep 1000 & echo $!; wait' & wait"])
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = root.id().unwrap();
        let mut stdout = BufReader::new(root.stdout.take().unwrap());
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), stdout.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let grandchild: u32 = line.trim().parse().unwrap();

        let tree = collect_process_tree(pid).await;
        assert_eq!(tree.len(), 3, "{tree:?}");
        assert_eq!(tree.first(), Some(&pid));
        assert_eq!(tree.last(), Some(&grandchild));

        let known = KnownProcess::find(pid).unwrap();
        let ((), status) = tokio::join!(reap_process_tree(&known, WAIT, WAIT), root.wait());
        status.unwrap();
        // The pipe closes only when every process of the tree is gone.
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stdout.read_to_end(&mut rest))
            .await
            .unwrap()
            .unwrap();
    }
}
