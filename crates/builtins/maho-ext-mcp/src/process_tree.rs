#[cfg(any(windows, test))]
use maho_agent::harness::env::windows_process_probe::{ProcessRow, tree_kill_plan};
use maho_support::process_probe::{KnownProcess, ProcessProbe, probe};
use std::time::Duration;

/// `root` and its descendants; empty when `root` is gone.
#[cfg(unix)]
pub fn collect_process_tree(root: u32) -> Vec<u32> {
    let Some(root) = KnownProcess::find(root) else {
        return Vec::new();
    };
    let below = known_below(&root);
    std::iter::once(root)
        .chain(below)
        .map(|process| process.pid)
        .collect()
}

#[cfg(windows)]
pub fn collect_process_tree(root: u32) -> Vec<u32> {
    maho_agent::harness::env::windows_process_probe::process_tree(root)
}

/// Every process below `root` right now; empty when its pid names another process by now.
#[cfg(unix)]
fn known_below(root: &KnownProcess) -> Vec<KnownProcess> {
    use maho_tools::process_descendants::{DESCENDANT_SNAPSHOT_TIMEOUT_MS, snapshot_descendants};
    let found = snapshot_descendants(root.pid, DESCENDANT_SNAPSHOT_TIMEOUT_MS).unwrap_or_default();
    // Asked after the listing: the pid was not reused while the listing was made.
    if !root.is_running() {
        return Vec::new();
    }
    found
        .pids
        .into_keys()
        .filter_map(KnownProcess::find)
        .collect()
}

/// [`known_below`] off the event loop: macOS runs `ps` for the listing.
#[cfg(unix)]
async fn list_below(root: &KnownProcess) -> Vec<KnownProcess> {
    let root = root.clone();
    tokio::task::spawn_blocking(move || known_below(&root))
        .await
        .unwrap_or_default()
}

/// Signals each of `known` that is still the recorded process. One that refuses the signal, such as
/// one of another user, does not keep the others.
#[cfg(unix)]
fn signal_known(known: &[KnownProcess], signal: rustix::process::Signal) {
    for process in known.iter().filter(|process| process.is_running()) {
        if let Some(pid) = i32::try_from(process.pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process(pid, signal);
        }
    }
}

pub fn is_process_alive(pid: u32) -> bool {
    matches!(probe(pid), ProcessProbe::Alive { .. })
}

/// Returns when none of `known` runs any more, at the latest after `timeout`.
async fn wait_for_dead(known: &[KnownProcess], timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline && known.iter().any(KnownProcess::is_running) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Ends `root` and its descendants: with SIGTERM first, and what is left after `term_wait` with
/// SIGKILL. A process that got one of their pids meanwhile is spared.
#[cfg(unix)]
pub async fn reap_process_tree(root: &KnownProcess, term_wait: Duration, kill_wait: Duration) {
    if !root.is_running() {
        return;
    }
    let mut known = list_below(root).await;
    known.push(root.clone());
    signal_known(&known, rustix::process::Signal::TERM);
    wait_for_dead(&known, term_wait).await;
    if !known.iter().any(KnownProcess::is_running) {
        return;
    }
    let mut started = list_below(root).await;
    started.retain(|process| !known.contains(process));
    known.append(&mut started);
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
    #[tokio::test]
    async fn proc_scan_finds_grandchildren_and_the_reap_ends_them() {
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

        let tree = collect_process_tree(pid);
        assert_eq!(tree.len(), 3, "{tree:?}");
        assert_eq!(tree.first(), Some(&pid));
        assert!(tree.contains(&grandchild));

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
