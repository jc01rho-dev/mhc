use std::{
    collections::{HashMap, HashSet, VecDeque},
    process::Stdio,
    time::Duration,
};

pub struct TerminateProcessTreesOptions {
    pub grace_ms: u64,
    pub kill_wait_ms: Option<u64>,
    pub owner_pid: Option<u32>,
}

pub async fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // PERF-DIVERGENCE(senpi process-tree): upstream polls via process.kill(pid, 0); this port uses a rustix kill(pid,0) syscall instead of spawning `kill -0`. Same answer as upstream: success or EPERM (the process exists but belongs to another user) is alive, ESRCH is not.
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
    // PERF-DIVERGENCE(senpi process-tree): Windows has no kill(pid, 0); upstream's
    // process.kill(pid, 0) opens the process handle, and this port does the same Win32 probe
    // instead of spawning `tasklist.exe` for every poll tick.
    #[cfg(windows)]
    {
        maho_agent::harness::env::windows_process_probe::is_process_alive(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

#[cfg(unix)]
fn unix_signal(signal: &str) -> Option<rustix::process::Signal> {
    use rustix::process::Signal;
    Some(match signal.strip_prefix('-')? {
        "HUP" | "1" => Signal::HUP,
        "INT" | "2" => Signal::INT,
        "QUIT" | "3" => Signal::QUIT,
        "KILL" | "9" => Signal::KILL,
        "TERM" | "15" => Signal::TERM,
        _ => return None,
    })
}

pub async fn signal_process(pid: u32, signal: &str) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    if let Some(sig) = unix_signal(signal) {
        return i32::try_from(pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
            .is_some_and(|pid| rustix::process::kill_process(pid, sig).is_ok());
    }
    tokio::process::Command::new("kill")
        .args([signal, "--", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

async fn ps(args: &[&str]) -> String {
    bounded_process_output(
        tokio::process::Command::new("ps").args(args),
        16 * 1024 * 1024,
    )
    .await
}

async fn bounded_process_output(command: &mut tokio::process::Command, max_bytes: u64) -> String {
    use tokio::io::AsyncReadExt;
    let Ok(mut child) = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return String::new();
    };
    let Some(stdout) = child.stdout.take() else {
        return String::new();
    };
    let mut output = Vec::new();
    let mut limited = AsyncReadExt::take(stdout, max_bytes + 1);
    let read = limited.read_to_end(&mut output);
    if tokio::time::timeout(Duration::from_secs(5), read)
        .await
        .is_err()
    {
        let _ = child.start_kill();
        return String::new();
    }
    if output.len() as u64 > max_bytes {
        output.truncate(max_bytes as usize);
        if let Err(error) = child.start_kill() {
            maho_ext_api::diagnostic(&format!("process table capture retirement failed: {error}"));
        }
    }
    if let Err(error) = child.wait().await {
        maho_ext_api::diagnostic(&format!("process table capture wait failed: {error}"));
    }
    String::from_utf8_lossy(&output).into_owned()
}

pub async fn read_process_table() -> HashMap<u32, Vec<u32>> {
    let mut table: HashMap<u32, Vec<u32>> = HashMap::new();
    if cfg!(windows) {
        return table;
    }
    for line in ps(&["-axo", "pid=,ppid="]).await.lines() {
        let mut fields = line.split_whitespace();
        if let (Some(Ok(pid)), Some(Ok(parent))) =
            (fields.next().map(str::parse), fields.next().map(str::parse))
        {
            table.entry(parent).or_default().push(pid);
        }
    }
    table
}

pub fn collect_descendants(table: &HashMap<u32, Vec<u32>>, roots: &[u32]) -> Vec<u32> {
    let mut seen: HashSet<_> = roots.iter().copied().collect();
    let mut queue: VecDeque<_> = roots.iter().copied().collect();
    let mut descendants = Vec::new();
    while let Some(parent) = queue.pop_front() {
        for child in table.get(&parent).into_iter().flatten() {
            if seen.insert(*child) {
                descendants.push(*child);
                queue.push_back(*child);
            }
        }
    }
    descendants
}

pub fn owned_roots(table: &HashMap<u32, Vec<u32>>, parent_pid: u32, roots: &[u32]) -> Vec<u32> {
    roots
        .iter()
        .copied()
        .filter(|root| {
            table
                .get(&parent_pid)
                .is_some_and(|children| children.contains(root))
        })
        .collect()
}

async fn without_zombies(pids: Vec<u32>) -> Vec<u32> {
    if pids.is_empty() || cfg!(windows) {
        return pids;
    }
    let ids = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let mut zombies = HashSet::new();
    for line in ps(&["-o", "pid=,stat=", "-p", &ids]).await.lines() {
        let mut fields = line.split_whitespace();
        if let (Some(Ok(pid)), Some(state)) = (fields.next().map(str::parse::<u32>), fields.next())
            && state.starts_with('Z')
        {
            zombies.insert(pid);
        }
    }
    pids.into_iter()
        .filter(|pid| !zombies.contains(pid))
        .collect()
}

async fn wait_for_exit(pids: &[u32], grace_ms: u64) -> Vec<u32> {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(grace_ms);
    let mut remaining = Vec::new();
    for pid in pids {
        if is_process_alive(*pid).await {
            remaining.push(*pid);
        }
    }
    remaining = without_zombies(remaining).await;
    let mut zombie_check = tokio::time::Instant::now() + Duration::from_millis(250);
    while !remaining.is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let mut live = Vec::new();
        for pid in remaining {
            if is_process_alive(pid).await {
                live.push(pid);
            }
        }
        remaining = live;
        if !remaining.is_empty() && tokio::time::Instant::now() >= zombie_check {
            remaining = without_zombies(remaining).await;
            zombie_check = tokio::time::Instant::now() + Duration::from_millis(250);
        }
    }
    remaining
}

#[cfg(unix)]
pub(super) type ScopedGroups = HashMap<u32, uuid::Uuid>;

#[cfg(unix)]
async fn group_members(groups: &ScopedGroups) -> HashMap<u32, HashMap<u32, u32>> {
    let mut members = HashMap::<u32, HashMap<u32, u32>>::new();
    for line in ps(&["-axo", "pid=,pgid=,ppid="]).await.lines() {
        let mut fields = line.split_whitespace().map(str::parse::<u32>);
        if let (Some(Ok(pid)), Some(Ok(group)), Some(Ok(parent))) =
            (fields.next(), fields.next(), fields.next())
            && groups.contains_key(&group)
        {
            members.entry(group).or_default().insert(pid, parent);
        }
    }
    members
}

#[cfg(target_os = "linux")]
async fn has_scope_marker(pid: u32, marker: &str) -> bool {
    std::fs::read(format!("/proc/{pid}/environ")).is_ok_and(|env| {
        env.split(|byte| *byte == 0)
            .any(|entry| entry == marker.as_bytes())
    })
}

#[cfg(target_os = "macos")]
async fn has_scope_marker(pid: u32, marker: &str) -> bool {
    // Darwin's -E appends the environment to argv. Never accept an argument as evidence.
    let pid = pid.to_string();
    let argv = ps(&["-ww", "-p", &pid, "-o", "command="]).await;
    let argv = argv.trim_end();
    !argv.is_empty()
        && ps(&["-Eww", "-p", &pid, "-o", "command="])
            .await
            .strip_prefix(argv)
            .and_then(|tail| tail.strip_prefix(' '))
            .is_some_and(|env| env.split_whitespace().any(|entry| entry == marker))
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
async fn has_scope_marker(_pid: u32, _marker: &str) -> bool {
    // Without an environment probe, leave retirement to EOF on worker exit.
    false
}

/// The parent-checked tree sweep misses members of a scoped group whose leader has
/// exited: they have already been reparented outside the worker.
#[cfg(unix)]
pub(super) async fn retire_scoped_groups(
    groups: ScopedGroups,
    worker: Option<u32>,
    scope_root: Option<&std::path::Path>,
) {
    use rustix::process::{Pid, getpgid, getpgrp, test_kill_process};
    use tokio::{io::AsyncWriteExt, net::unix::pipe};

    let Some(scope_root) = scope_root else {
        return;
    };
    let Some(root) = scope_root.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    if groups.is_empty() {
        return;
    }
    let mut signalled = Vec::new();
    for (group, members) in group_members(&groups).await {
        let Some(pgid) = i32::try_from(group).ok().and_then(Pid::from_raw) else {
            continue;
        };
        if group <= 1 || Some(group) == worker || pgid == getpgrp() {
            continue;
        }
        // The event supplies only a candidate. Bind it to the host's worker-specific
        // root and require a current member, even when the leader was never reaped.
        let identity = format!("{root}:{}", groups[&group]);
        let marker = format!("__SENPI_SCOPE_GROUP={identity}");
        for &pid in members.keys() {
            let Some(member) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
                continue;
            };
            if !has_scope_marker(pid, &marker).await || getpgid(Some(member)) != Ok(pgid) {
                continue;
            }
            // A live leader must still be the worker's child. Absence alone is never proof.
            match members.get(&group) {
                Some(&parent) if Some(parent) == worker => (),
                None if test_kill_process(pgid) == Err(rustix::io::Errno::SRCH) => (),
                _ => break,
            }
            // A final getpgid check cannot exclude recycling between check and killpg.
            // Address the spawn's private FIFO instead. Only its reader signals group 0,
            // so even concurrent disposal cannot redirect the signal to another group.
            let path = scope_root.join(groups[&group].to_string());
            let request = async {
                let mut sender = pipe::OpenOptions::new().open_sender(path)?;
                let message = format!("KILL:{group}:{identity}\n");
                sender.write_all(message.as_bytes()).await
            };
            match tokio::time::timeout(Duration::from_secs(1), request).await {
                Ok(Ok(())) => signalled.extend(members.keys().copied()),
                Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => (),
                Ok(Err(error)) => maho_ext_api::diagnostic(&format!(
                    "scoped group {group} retirement failed: {error}"
                )),
                Err(_) => {
                    maho_ext_api::diagnostic(&format!("scoped group {group} retirement timed out"))
                }
            }
            break;
        }
    }
    if !signalled.is_empty() {
        wait_for_exit(&signalled, 1000).await;
    }
}

pub async fn terminate_process_trees(roots: &[u32], options: TerminateProcessTreesOptions) {
    let mut live = Vec::new();
    for pid in roots {
        if is_process_alive(*pid).await {
            live.push(*pid);
        }
    }
    if live.is_empty() {
        return;
    }
    if cfg!(windows) {
        let rows = maho_agent::harness::env::windows_process_probe::process_rows();
        for root in live {
            let plan = maho_agent::harness::env::windows_process_probe::tree_kill_plan(
                &rows,
                root,
                std::process::id(),
            );
            if plan.kill.is_empty() {
                continue;
            }
            maho_agent::harness::env::windows_process_probe::terminate_all(&plan.kill);
            let remaining: Vec<u32> = plan
                .kill
                .iter()
                .copied()
                .filter(|pid| {
                    *pid > 1
                        && maho_agent::harness::env::windows_process_probe::is_process_alive(*pid)
                })
                .collect();
            if remaining.is_empty() {
                continue;
            }
            let mut args = vec!["/F".to_owned()];
            for pid in remaining {
                args.extend(["/PID".to_owned(), pid.to_string()]);
            }
            // Start the cleanup tool by its full path below SystemRoot: PATH may lack System32
            // (senpi#9446). The list holds only paths that exist, then the bare name as the last
            // resort.
            let taskkill =
                maho_tools::shell::windows_taskkill_candidates(&maho_support::env_vars().collect())
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| "taskkill.exe".to_owned());
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                tokio::process::Command::new(taskkill)
                    .args(&args)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status(),
            )
            .await;
        }
        return;
    }
    let table = read_process_table().await;
    let roots = options
        .owner_pid
        .map_or_else(|| live.clone(), |owner| owned_roots(&table, owner, &live));
    if roots.is_empty() {
        return;
    }
    let descendants = collect_descendants(&table, &roots);
    let targets: Vec<_> = roots.into_iter().chain(descendants).collect();
    for pid in &targets {
        signal_process(*pid, "-TERM").await;
    }
    let survivors = wait_for_exit(&targets, options.grace_ms).await;
    for pid in &survivors {
        signal_process(*pid, "-KILL").await;
    }
    if !survivors.is_empty() {
        wait_for_exit(&survivors, options.kill_wait_ms.unwrap_or(options.grace_ms)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Keep each member alive on its own input pipe. Spawning them as siblings lets
    // the test reap each generation before retirement, without relying on init.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn member(group: u32, marker: &str) -> tokio::process::Child {
        tokio::process::Command::new("cat")
            .process_group(i32::try_from(group).unwrap())
            .env("__SENPI_SCOPE_GROUP", marker)
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn anchor(
        group: u32,
        root: &std::path::Path,
        id: uuid::Uuid,
        marker: &str,
    ) -> (tokio::process::Child, std::fs::File) {
        let fifo = root.join(id.to_string());
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let lease = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo)
            .unwrap();
        let reader = std::fs::File::open(fifo).unwrap();
        let child = tokio::process::Command::new("sh")
            .args([
                "-c",
                r#"read -r request && [ "$request" = "$1" ] && kill -KILL 0"#,
                "anchor",
            ])
            .arg(format!(
                "KILL:{group}:{}:{id}",
                root.file_name().unwrap().to_str().unwrap()
            ))
            .process_group(i32::try_from(group).unwrap())
            .env("__SENPI_SCOPE_GROUP", marker)
            .stdin(reader)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        (child, lease)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn leader_absence_does_not_authorize_another_workers_group() {
        let id = uuid::Uuid::new_v4();
        let mut leader = member(0, "other");
        let group = leader.id().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut survivor, _lease) = anchor(group, dir.path(), id, &format!("other:{id}"));
        leader.kill().await.unwrap();

        retire_scoped_groups(
            ScopedGroups::from([(group, id)]),
            Some(std::process::id()),
            Some(dir.path()),
        )
        .await;
        assert!(survivor.try_wait().unwrap().is_none());
        survivor.kill().await.unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn only_the_matching_spawn_retires_a_group_after_member_turnover() {
        use std::os::unix::process::ExitStatusExt;

        let id = uuid::Uuid::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let marker = format!("{}:{id}", dir.path().file_name().unwrap().to_str().unwrap());
        let mut leader = member(0, &marker);
        let group = leader.id().unwrap();
        let mut original = member(group, &marker);
        leader.kill().await.unwrap();
        let (mut replacement, _lease) = anchor(group, dir.path(), id, &marker);
        original.kill().await.unwrap();

        let worker = Some(std::process::id());
        let root = Some(dir.path());
        retire_scoped_groups(
            ScopedGroups::from([(group, uuid::Uuid::new_v4())]),
            worker,
            root,
        )
        .await;
        assert!(replacement.try_wait().unwrap().is_none());
        retire_scoped_groups(ScopedGroups::from([(group, id)]), worker, root).await;
        let status = tokio::time::timeout(Duration::from_secs(3), replacement.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.signal(), Some(9));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn anchor_retires_an_unmarked_successor_but_a_stale_group_cannot_be_signalled() {
        use std::os::unix::process::ExitStatusExt;

        let dir = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::new_v4();
        let marker = format!("{}:{id}", dir.path().file_name().unwrap().to_str().unwrap());
        let mut leader = member(0, &marker);
        let group = leader.id().unwrap();
        let (mut guard, _lease) = anchor(group, dir.path(), id, &marker);
        let mut original = member(group, &marker);
        leader.kill().await.unwrap();
        let mut successor = tokio::process::Command::new("cat")
            .env_clear()
            .process_group(i32::try_from(group).unwrap())
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        original.kill().await.unwrap();
        let worker = Some(std::process::id());
        let root = Some(dir.path());
        retire_scoped_groups(ScopedGroups::from([(group, id)]), worker, root).await;
        tokio::time::timeout(Duration::from_secs(3), async {
            assert_eq!(guard.wait().await.unwrap().signal(), Some(9));
            assert_eq!(successor.wait().await.unwrap().signal(), Some(9));
        })
        .await
        .unwrap();

        // Simulate a stale registration even with a copied marker. No live reader can
        // redirect the request to the new group, and there is no numeric fallback.
        drop(_lease);
        let mut unrelated = member(0, &marker);
        let recycled = unrelated.id().unwrap();
        retire_scoped_groups(ScopedGroups::from([(recycled, id)]), worker, root).await;
        assert!(unrelated.try_wait().unwrap().is_none());
        unrelated.kill().await.unwrap();
    }

    #[tokio::test]
    async fn process_output_is_bounded_and_preserves_nonzero_partial_output() {
        let mut command = if cfg!(windows) {
            let mut cmd = tokio::process::Command::new("node");
            cmd.args(["-e", "process.stdout.write('123456789')"]);
            cmd
        } else {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.args(["-c", "printf 123456789"]);
            cmd
        };
        assert_eq!(bounded_process_output(&mut command, 8).await, "12345678");
        let mut command = if cfg!(windows) {
            let mut cmd = tokio::process::Command::new("node");
            cmd.args(["-e", "process.stdout.write('42 1'); process.exit(1)"]);
            cmd
        } else {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.args(["-c", "printf '42 1'; exit 1"]);
            cmd
        };
        assert_eq!(bounded_process_output(&mut command, 8).await, "42 1");
    }
}
