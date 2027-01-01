//! Port of the shell-resolution and detached-child registry of senpi
//! `packages/coding-agent/src/utils/shell.ts`. It lives in maho-tools because the core shell
//! tools, hooks, terminal tools and the CLI shutdown paths must share one registry.

use maho_agent::shell_lookup::{configured_bash, find_system_unix_bash};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{LazyLock, Mutex, MutexGuard, OnceLock, PoisonError},
};

/// Family of a resolved shell executable, used to pick invocation arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellKind {
    Bash,
    Sh,
    Cmd,
    Powershell,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellConfig {
    pub shell: String,
    pub args: Vec<String>,
    pub command_transport: Option<&'static str>,
    pub kind: Option<ShellKind>,
}

pub use maho_agent::shell_lookup::{
    GIT_BASH_PATH_ENV, RUN_COMMAND_FROM_ENV, SHELL_COMMAND_ENV, SYSTEM_SHELL,
    find_system_windows_bash, is_cygwin_shell, is_wsl_launcher, put_shell_command_env,
    shell_invocation,
};

/// `isWslLauncherPath`: Windows' own launcher (`System32`, `Sysnative`) or the Store WSL app
/// execution alias (`Microsoft\WindowsApps`), which runs the same legacy entry point and takes its
/// command on stdin.
fn is_legacy_wsl_bash_path(path: &str) -> bool {
    let normalized = path.replace('/', "\\").to_lowercase();
    let anchored = normalized
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        && normalized.get(1..).is_some_and(|rest| {
            matches!(
                rest,
                ":\\windows\\system32\\bash.exe" | ":\\windows\\sysnative\\bash.exe"
            )
        });
    anchored || normalized.ends_with("\\microsoft\\windowsapps\\bash.exe")
}

/// Classify a shell executable by its basename so non-bash shells get correct args.
pub fn resolve_shell_kind(path: &str) -> ShellKind {
    let normalized = path.replace('\\', "/").to_lowercase();
    let base = normalized.rsplit('/').next().unwrap_or_default();
    match base.strip_suffix(".exe").unwrap_or(base) {
        "cmd" => ShellKind::Cmd,
        "powershell" | "pwsh" => ShellKind::Powershell,
        "sh" => ShellKind::Sh,
        _ => ShellKind::Bash,
    }
}

fn get_bash_shell_config(shell: &str) -> ShellConfig {
    if is_legacy_wsl_bash_path(shell) {
        ShellConfig {
            shell: shell.to_owned(),
            args: vec!["-s".to_owned()],
            command_transport: Some("stdin"),
            kind: Some(ShellKind::Bash),
        }
    } else if is_cygwin_shell(shell) {
        // Git Bash and MSYS2 parse the command line again; the command rides in the environment
        // and is unset before it runs (senpi#9822).
        ShellConfig {
            shell: shell.to_owned(),
            args: vec!["-c".to_owned(), RUN_COMMAND_FROM_ENV.to_owned()],
            command_transport: Some("env"),
            kind: Some(ShellKind::Bash),
        }
    } else {
        ShellConfig {
            shell: shell.to_owned(),
            args: vec!["-c".to_owned()],
            command_transport: None,
            kind: Some(ShellKind::Bash),
        }
    }
}

/// `getShellConfigForPath`: cmd.exe uses `/c`, PowerShell `-NoProfile -Command`, bash/sh `-c`
/// (or WSL bash `-s` via stdin).
pub fn shell_config_for_path(path: &str) -> ShellConfig {
    let kind = resolve_shell_kind(path);
    let args: &[&str] = match kind {
        ShellKind::Cmd => &["/c"],
        ShellKind::Powershell => &["-NoProfile", "-Command"],
        ShellKind::Sh => {
            // Git's sh.exe on Windows is a Cygwin program too, so it gets the same transport.
            let mut config = get_bash_shell_config(path);
            config.kind = Some(ShellKind::Sh);
            return config;
        }
        ShellKind::Bash => return get_bash_shell_config(path),
    };
    ShellConfig {
        shell: path.to_owned(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        command_transport: None,
        kind: Some(kind),
    }
}

/// `getShellConfig(customShellPath)`. Resolution order:
/// 1. User-specified shellPath; `system` asks for the shell of this machine, which is this
///    port's default (senpi#10005)
/// 2. `SENPI_GIT_BASH_PATH`
/// 3. On Windows: Git Bash in known locations, then bash on PATH, never WSL
/// 4. On Unix: /bin/bash, then bash on PATH, then fallback to sh
pub fn get_shell_config(custom_shell_path: Option<&str>) -> Result<ShellConfig, String> {
    if let Some(path) = custom_shell_path.filter(|path| !path.is_empty() && *path != SYSTEM_SHELL) {
        return if Path::new(path).exists() {
            Ok(shell_config_for_path(path))
        } else {
            Err(format!("Custom shell path not found: {path}"))
        };
    }
    if let Some(config) = cached_default_shell() {
        return Ok(config);
    }
    let resolved = resolve_default_shell();
    if let Ok(config) = &resolved {
        *CACHED_SHELL
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(config.clone());
    }
    resolved
}

/// The default shell cannot change while the process runs, and resolving it can probe every PATH
/// directory; every bash tool call would otherwise pay for that.
static CACHED_SHELL: OnceLock<Mutex<Option<ShellConfig>>> = OnceLock::new();

fn cached_default_shell() -> Option<ShellConfig> {
    CACHED_SHELL
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn resolve_default_shell() -> Result<ShellConfig, String> {
    let configured = configured_bash(&|name| std::env::var_os(name), &|path| {
        Path::new(path).exists()
    });
    if let Some(configured) = configured {
        return configured.map(|path| shell_config_for_path(&path));
    }
    if cfg!(windows) {
        return find_system_windows_bash()
            .shell("Set shellPath in settings.json")
            .map(get_bash_shell_config);
    }
    if let Some(bash) = find_system_unix_bash() {
        return Ok(get_bash_shell_config(&bash));
    }
    Ok(ShellConfig {
        shell: "sh".to_owned(),
        args: vec!["-c".to_owned()],
        command_transport: None,
        kind: None,
    })
}

/// A detached child we own until its whole process group is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrackedDetachedChild {
    pub pid: i32,
    pub pgid: i32,
    pub leader_exited: bool,
}

/// Detached children are tracked as process GROUPS on unix so shutdown (SIGHUP/SIGTERM) kills
/// what a shell backgrounded (`sleep 30 &`, `nohup server &`) after the shell itself exited.
static TRACKED: LazyLock<Mutex<BTreeMap<i32, TrackedDetachedChild>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));
fn tracked() -> MutexGuard<'static, BTreeMap<i32, TrackedDetachedChild>> {
    TRACKED.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn track_detached_child_pid(pid: i32) {
    tracked().insert(
        pid,
        TrackedDetachedChild {
            pid,
            pgid: pid,
            leader_exited: false,
        },
    );
}
pub fn untrack_detached_child_pid(pid: i32) {
    tracked().remove(&pid);
}
/// Read-only snapshot of the tracked groups (diagnostics and tests).
pub fn list_tracked_detached_children() -> Vec<TrackedDetachedChild> {
    tracked().values().copied().collect()
}

#[cfg(unix)]
fn signal_target_exists(target: i32) -> bool {
    // EPERM means the target exists but is not ours to signal; only ESRCH proves it is gone.
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(target), None)
        != Err(nix::errno::Errno::ESRCH)
}
#[cfg(unix)]
fn process_group_is_alive(pgid: i32) -> bool {
    signal_target_exists(-pgid)
}
#[cfg(unix)]
fn tracked_detached_child_is_gone(entry: &TrackedDetachedChild) -> bool {
    if process_group_is_alive(entry.pgid) {
        return false;
    }
    // A leader that already exited must not be probed by pid: that number can be recycled.
    entry.leader_exited || !signal_target_exists(entry.pid)
}

/// Record that a tracked child exited. On unix the entry stays while its process group has members.
/// Elsewhere it is dropped, as upstream does: Windows has no process group to probe, and the pid
/// of an exited process can belong to an unrelated one by the time shutdown kills by pid.
pub fn note_detached_child_exited(pid: i32) {
    let mut tracked = tracked();
    #[cfg(unix)]
    if let Some(entry) = tracked.get_mut(&pid)
        && process_group_is_alive(entry.pgid)
    {
        entry.leader_exited = true;
        return;
    }
    tracked.remove(&pid);
}

/// Drop tracked groups that have no members left, so a long session cannot accumulate entries.
/// Only unix keeps an entry after its child exited (see [`note_detached_child_exited`]).
pub fn prune_tracked_detached_children() {
    #[cfg(unix)]
    tracked().retain(|_, entry| !tracked_detached_child_is_gone(entry));
}

pub fn kill_tracked_detached_children() {
    prune_tracked_detached_children();
    take_each_tracked(&TRACKED, |entry| {
        #[cfg(unix)]
        kill_tracked_detached_group(entry);
        #[cfg(not(unix))]
        if let Ok(pid) = u32::try_from(entry.pid) {
            kill_windows_process_tree(
                pid,
                &windows_taskkill_candidates(&maho_support::env_vars().collect()),
            );
        }
    });
}

/// Takes the tracked children out one by one until none is left. The lock is free during `kill`, which can take
/// seconds on Windows while the runtime thread records that another child ended. Each child stays tracked until its
/// turn: one that ends before is not killed, as its pid may belong to another process by then, and one that is added
/// meanwhile still gets its turn.
fn take_each_tracked(
    tracked: &Mutex<BTreeMap<i32, TrackedDetachedChild>>,
    mut kill: impl FnMut(&TrackedDetachedChild),
) {
    let next = || {
        let mut tracked = tracked.lock().unwrap_or_else(PoisonError::into_inner);
        tracked.pop_first().map(|(_, entry)| entry)
    };
    while let Some(entry) = next() {
        kill(&entry);
    }
}

/// Kill a tracked group on unix. A stale leader pid is never signalled directly.
#[cfg(unix)]
fn kill_tracked_detached_group(entry: &TrackedDetachedChild) {
    use nix::{
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    if kill(Pid::from_raw(-entry.pgid), Signal::SIGKILL).is_ok() || entry.leader_exited {
        return;
    }
    kill_ungrouped_tree(entry.pid);
}

/// End `pid` and the processes below it one by one, for a child that is in the process group of mhc and so cannot be
/// ended as a group. `pid` must not have been waited for.
#[cfg(unix)]
fn kill_ungrouped_tree(pid: i32) {
    use crate::process_descendants::{
        DESCENDANT_SNAPSHOT_TIMEOUT_MS, DescendantSnapshot, signal_descendants,
        snapshot_descendants,
    };
    use nix::{
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    /// Only a process that cannot be stopped, such as one of another user, starts more after this.
    const STOP_ROUNDS: usize = 16;
    let root = Pid::from_raw(pid);
    // A stopped process starts no other one, and its children keep it as their parent.
    if kill(root, Signal::SIGSTOP).is_err() {
        return;
    }
    let mut tree = DescendantSnapshot::default();
    for _ in 0..STOP_ROUNDS {
        let Some(mut found) = u32::try_from(pid)
            .ok()
            .and_then(|pid| snapshot_descendants(pid, DESCENDANT_SNAPSHOT_TIMEOUT_MS))
        else {
            break;
        };
        found.pids.retain(|pid, _| !tree.pids.contains_key(pid));
        if found.pids.is_empty() {
            break;
        }
        signal_descendants(&found, "SIGSTOP");
        tree.pids.append(&mut found.pids);
    }
    signal_descendants(&tree, "SIGKILL");
    let _already_dead = kill(root, Signal::SIGKILL);
}

/// Ordered `taskkill` launchers to try, most reliable first.
///
/// Each candidate is a filesystem probe, so the resolved list is memoized per environment; this
/// runs on every tree kill and the probe would otherwise repeat dozens of times per session.
pub fn windows_taskkill_candidates(env: &BTreeMap<String, String>) -> Vec<String> {
    static CACHE: OnceLock<Mutex<BTreeMap<Vec<String>, Vec<String>>>> = OnceLock::new();
    // Keyed by the environment variables the resolution reads, not by a constant: two callers
    // with different `SystemRoot`/`windir` must not share one list.
    let key: Vec<String> = ["SystemDrive", "SystemRoot", "SYSTEMROOT", "windir"]
        .into_iter()
        .filter_map(|name| env.get(name).map(|value| format!("{name}={value}")))
        .collect();
    let cache = CACHE.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Some(cached) = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
    {
        return cached.clone();
    }
    let resolved = resolve_taskkill_candidates(env);
    cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key, resolved.clone());
    resolved
}

fn resolve_taskkill_candidates(env: &BTreeMap<String, String>) -> Vec<String> {
    let drive = env
        .get("SystemDrive")
        .filter(|drive| !drive.is_empty())
        .map(|drive| format!("{drive}\\Windows"));
    let roots = [
        env.get("SystemRoot"),
        env.get("SYSTEMROOT"),
        env.get("windir"),
        drive.as_ref(),
    ];
    let mut paths = Vec::new();
    for root in roots.into_iter().flatten().filter(|root| !root.is_empty()) {
        for directory in ["System32", "Sysnative"] {
            let path = Path::new(root)
                .join(directory)
                .join("taskkill.exe")
                .to_string_lossy()
                .into_owned();
            if !paths.contains(&path) && Path::new(&path).exists() {
                paths.push(path);
            }
        }
    }
    paths.push("taskkill.exe".to_owned());
    paths
}

#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Use the shared bounded, creation-time-qualified Windows tree killer.
/// Synchronous on purpose: shutdown callers may exit immediately afterwards.
#[cfg(windows)]
pub fn kill_windows_process_tree(pid: u32, taskkill_paths: &[String]) {
    maho_agent::harness::env::nodejs::kill_windows_process_tree(pid, taskkill_paths);
}
/// `taskkill` arguments ending only `root_pid` and its creation-time-checked descendants by
/// explicit `/PID` (upstream #14727): `/T` is never used, because Windows keeps a recycled
/// `ParentProcessId` and `/T` would also end an older unrelated process. Empty when the process
/// list cannot be read, which signals nothing rather than falling back to a recursive kill.
pub fn windows_tree_kill_taskkill_args(root_pid: u32) -> Vec<String> {
    let rows = maho_agent::harness::env::windows_process_tree::list_windows_process_rows_sync(5000);
    maho_agent::harness::env::windows_process_tree::windows_taskkill_args(
        rows.as_deref(),
        root_pid,
        std::process::id(),
        true,
    )
}

/// Kill a process and all its children (cross-platform).
pub fn kill_process_tree(pid: i32) {
    #[cfg(unix)]
    {
        use nix::{
            sys::signal::{Signal, kill},
            unistd::Pid,
        };
        if kill(Pid::from_raw(-pid), Signal::SIGKILL).is_err() {
            kill_ungrouped_tree(pid);
        }
    }
    #[cfg(not(unix))]
    if let Ok(pid) = u32::try_from(pid) {
        kill_windows_process_tree(
            pid,
            &windows_taskkill_candidates(&maho_support::env_vars().collect()),
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;

    /// A shell in this process's group whose grandchild holds its output open; the receiver hears when that output ends,
    /// which is when the last process below the shell has ended.
    fn shell_with_a_grandchild() -> (Child, mpsc::Receiver<()>) {
        let mut child = Command::new("sh")
            .args(["-c", "sh -c '(echo started; exec sleep 60) & wait' & wait"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn the shell");
        let mut output = BufReader::new(child.stdout.take().expect("output"));
        let mut line = String::new();
        output.read_line(&mut line).expect("the first line");
        assert_eq!(line, "started\n");
        let (send, ended) = mpsc::channel();
        std::thread::spawn(move || {
            output
                .read_to_end(&mut Vec::new())
                .expect("read to the end");
            send.send(()).expect("the test waits for the end");
        });
        (child, ended)
    }

    #[test]
    fn shell_path_system_asks_for_the_shell_of_the_machine() {
        let resolved = get_shell_config(Some(SYSTEM_SHELL));
        assert!(
            !matches!(&resolved, Err(error) if error.contains("Custom shell path not found")),
            "{resolved:?}"
        );
        if let Ok(config) = resolved {
            assert_eq!(config, get_shell_config(None).expect("the default shell"));
        }
    }

    #[test]
    fn ending_a_child_that_leads_no_group_ends_what_is_below_it() {
        let tracked = |pid| {
            kill_tracked_detached_group(&TrackedDetachedChild {
                pid,
                pgid: pid,
                leader_exited: false,
            });
        };
        for end in [&kill_process_tree as &dyn Fn(i32), &tracked] {
            let (mut child, ended) = shell_with_a_grandchild();
            end(i32::try_from(child.id()).expect("pid"));
            ended
                .recv_timeout(Duration::from_secs(20))
                .expect("every process below the shell ends");
            assert!(!child.wait().expect("reap the shell").success());
        }
    }

    #[test]
    fn children_that_end_or_start_during_a_kill_are_not_blocked_nor_mixed_up() {
        let child = |pid| TrackedDetachedChild {
            pid,
            pgid: pid,
            leader_exited: false,
        };
        let tracked = Mutex::new(BTreeMap::from([(1, child(1)), (2, child(2))]));
        let mut killed = Vec::new();
        take_each_tracked(&tracked, |entry| {
            if entry.pid == 1 {
                // The kill of 1 still runs while 2 ends and 3 starts.
                let mut tracked = tracked.try_lock().expect("a kill does not hold the lock");
                tracked.remove(&2);
                tracked.insert(3, child(3));
            }
            killed.push(entry.pid);
        });
        assert_eq!(killed, [1, 3]);
        assert!(tracked.lock().expect("lock").is_empty());
    }
}
