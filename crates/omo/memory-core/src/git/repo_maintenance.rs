use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};

use std::io::Read;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitMaintenanceOptions {
    pub min_loose_objects: usize,
    pub timeout_ms: u64,
    pub executable: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitMaintenanceResult {
    Skipped {
        loose_objects: usize,
        packs_before: usize,
        packs_after: usize,
    },
    IntervalSuppressed,
    Packed {
        loose_objects_before: usize,
        loose_objects_after: usize,
    },
}

/// Packs loose objects, and folds the transfer packs a long-lived sync collects (#15139): each sync
/// round can receive a full-size pack, and nothing else ever consolidates them, so a repo reached
/// 29 GiB of 780 packs for a 112 MiB tree. Commits never run `gc --auto` (`gc.auto=0`, so a commit is
/// never held up by a repack), so without this a long-lived repo collects tens of thousands of loose
/// objects and every history walk slows down. git's `loose-objects` task writes them into a new pack
/// (it deletes loose copies only of objects that were already packed before it ran), then
/// `prune-packed` deletes the loose copies of everything now in a pack. The fold is a geometric
/// repack (#15420): it rolls the packs that break a factor-2 size progression, so equal-sized
/// duplicate transfer packs merge into one, and it carries every object of the packs it rolls
/// (unreachable ones included, none loosened), so it is safe while other processes keep committing.
/// Overlapping passes are kept apart by the caller's lock, not by git. (`incremental-repack` is left
/// out: it needs a multi-pack-index and fails on a repo that never had one.)
const MAX_PACKS_BEFORE_REPACK: usize = 16;

/// Reflogs and unreachable objects are dropped only past these grace periods (#15418), so the fresh
/// objects of a writer committing during the pass are never pruned. Pruning comes before the loose
/// pass: that pass packs every loose object, unreachable ones included, and `git prune` deletes
/// loose objects only.
const REFLOG_EXPIRE: &str = "30.days.ago";
const REFLOG_EXPIRE_UNREACHABLE: &str = "1.day.ago";
const PRUNE_EXPIRE: &str = "2.weeks.ago";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitMaintenanceError {
    Aborted,
    Io(String),
    Command(String),
    TimedOut(String),
}

static CHILD_PID: AtomicU64 = AtomicU64::new(0);

impl std::fmt::Display for GitMaintenanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Aborted => write!(f, "The operation was aborted"),
            Self::Io(message) | Self::Command(message) | Self::TimedOut(message) => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for GitMaintenanceError {}

pub fn run_memory_repo_maintenance(
    repo: &Path,
    options: &GitMaintenanceOptions,
    cancelled: &AtomicBool,
) -> Result<GitMaintenanceResult, GitMaintenanceError> {
    let (_, packs_before) = count_objects(
        repo,
        options.timeout_ms,
        cancelled,
        options.executable.as_deref(),
    )?;
    if packs_before >= MAX_PACKS_BEFORE_REPACK {
        run_git(
            repo,
            &["repack", "-d", "-l", "--geometric=2", "--quiet"],
            options.timeout_ms,
            cancelled,
            options.executable.as_deref(),
        )?;
        ensure_not_cancelled(cancelled)?;
    }
    let reflog_expire = format!("--expire={REFLOG_EXPIRE}");
    let reflog_expire_unreachable = format!("--expire-unreachable={REFLOG_EXPIRE_UNREACHABLE}");
    run_git(
        repo,
        &[
            "reflog",
            "expire",
            &reflog_expire,
            &reflog_expire_unreachable,
            "--all",
        ],
        options.timeout_ms,
        cancelled,
        options.executable.as_deref(),
    )?;
    ensure_not_cancelled(cancelled)?;
    let prune_expire = format!("--expire={PRUNE_EXPIRE}");
    run_git(
        repo,
        &["prune", &prune_expire],
        options.timeout_ms,
        cancelled,
        options.executable.as_deref(),
    )?;
    ensure_not_cancelled(cancelled)?;
    // Decided on the count after the fold (#15429): the fold can pack most of the loose objects.
    let (loose_before, packs_after) = count_objects(
        repo,
        options.timeout_ms,
        cancelled,
        options.executable.as_deref(),
    )?;
    if loose_before < options.min_loose_objects {
        return Ok(GitMaintenanceResult::Skipped {
            loose_objects: loose_before,
            packs_before,
            packs_after,
        });
    }
    run_git(
        repo,
        &["maintenance", "run", "--task=loose-objects", "--quiet"],
        options.timeout_ms,
        cancelled,
        options.executable.as_deref(),
    )?;
    ensure_not_cancelled(cancelled)?;
    run_git(
        repo,
        &["prune-packed", "--quiet"],
        options.timeout_ms,
        cancelled,
        options.executable.as_deref(),
    )?;
    let loose_after = count_loose_objects(
        repo,
        options.timeout_ms,
        cancelled,
        options.executable.as_deref(),
    )?;
    Ok(GitMaintenanceResult::Packed {
        loose_objects_before: loose_before,
        loose_objects_after: loose_after,
    })
}

pub fn maintain_repository(
    repo: &Path,
    stamp_key: &str,
    now: u64,
    interval_ms: u64,
    options: &GitMaintenanceOptions,
    cancelled: &AtomicBool,
) -> Result<GitMaintenanceResult, GitMaintenanceError> {
    let previous = match run_git(
        repo,
        &["config", "--local", "--get", stamp_key],
        options.timeout_ms,
        cancelled,
        options.executable.as_deref(),
    ) {
        Ok(value) => value.trim().parse::<u64>().ok(),
        Err(GitMaintenanceError::Command(_)) => None,
        Err(error) => return Err(error),
    };
    if previous.is_some_and(|last| now.saturating_sub(last) < interval_ms) {
        return Ok(GitMaintenanceResult::IntervalSuppressed);
    }
    run_git(
        repo,
        &["config", "--local", stamp_key, &now.to_string()],
        options.timeout_ms,
        cancelled,
        options.executable.as_deref(),
    )?;
    run_memory_repo_maintenance(repo, options, cancelled)
}

fn count_objects(
    repo: &Path,
    timeout_ms: u64,
    cancelled: &AtomicBool,
    executable: Option<&Path>,
) -> Result<(usize, usize), GitMaintenanceError> {
    let output = run_git(
        repo,
        &["count-objects", "-v"],
        timeout_ms,
        cancelled,
        executable,
    )?;
    let field = |name: &str| {
        output
            .lines()
            .find_map(|line| {
                line.strip_prefix(name)
                    .and_then(|value| value.parse::<usize>().ok())
            })
            .unwrap_or(0)
    };
    Ok((field("count: "), field("packs: ")))
}

fn count_loose_objects(
    repo: &Path,
    timeout_ms: u64,
    cancelled: &AtomicBool,
    executable: Option<&Path>,
) -> Result<usize, GitMaintenanceError> {
    let (loose_objects, _) = count_objects(repo, timeout_ms, cancelled, executable)?;
    Ok(loose_objects)
}

fn ensure_not_cancelled(cancelled: &AtomicBool) -> Result<(), GitMaintenanceError> {
    if cancelled.load(Ordering::Acquire) {
        return Err(GitMaintenanceError::Aborted);
    }
    Ok(())
}

fn run_git(
    repo: &Path,
    args: &[&str],
    timeout_ms: u64,
    cancelled: &AtomicBool,
    executable: Option<&Path>,
) -> Result<String, GitMaintenanceError> {
    if cancelled.load(Ordering::Acquire) {
        return Err(GitMaintenanceError::Aborted);
    }
    let mut command = Command::new(executable.unwrap_or_else(|| Path::new("git")));
    command
        .args(args)
        .current_dir(repo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A maintenance pass owns its git: the repack it starts runs pack-objects as a grandchild, and a
    // pass stopped on abort or timeout must stop that grandchild too, or it keeps writing a pack
    // behind the next pass (#15429). Only maintenance does this; a commit's backgrounded mirror push
    // must outlive the commit.
    // The pass writes packs, indexes and reflogs into an owner-only store, so its git runs under
    // the same umask 077 as every other memory git, whatever this process's umask (#15479).
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
        // SAFETY: umask is async-signal-safe and takes no pointer; nothing else runs between fork
        // and exec.
        #[allow(unsafe_code)]
        unsafe {
            command.pre_exec(|| {
                libc::umask(super::exec::OWNER_ONLY_UMASK);
                Ok(())
            });
        }
    }
    let mut child = command
        .spawn()
        .map_err(|error| GitMaintenanceError::Io(error.to_string()))?;
    CHILD_PID.store(u64::from(child.id()), Ordering::Release);
    run_child(&mut child, args, timeout_ms, cancelled)
}

#[cfg(test)]
pub fn child_pid_for_tests() -> u32 {
    CHILD_PID.load(Ordering::Acquire) as u32
}

/// Stop a maintenance git and everything it started: the repack it runs holds `pack-objects` as a
/// grandchild, so a stopped pass signals the whole process group, gives git a grace period to
/// remove its own lock and temporary files, and only then forces it.
fn terminate_child(child: &mut std::process::Child) -> std::io::Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        signal_tree(child.id(), libc::SIGTERM);
        let grace = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < grace {
            if child.try_wait()?.is_some() {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        signal_tree(child.id(), libc::SIGKILL);
    }
    #[cfg(not(unix))]
    child.kill()?;
    Ok(())
}

/// Signal the child's process group (it leads one when spawned by `run_git`), falling back to the
/// child alone when it has no group of its own (an injected executable in a test).
#[cfg(unix)]
#[allow(unsafe_code)]
fn signal_tree(pid: u32, signal: i32) {
    let pid = pid as libc::pid_t;
    // SAFETY: kill takes only a pid and a signal number; a stale pid answers ESRCH.
    if unsafe { libc::kill(-pid, signal) } != 0 {
        // SAFETY: the same call, now aimed at the single child.
        unsafe {
            libc::kill(pid, signal);
        }
    }
}

pub fn run_child(
    child: &mut std::process::Child,
    args: &[&str],
    timeout_ms: u64,
    cancelled: &AtomicBool,
) -> Result<String, GitMaintenanceError> {
    run_child_with_start(child, args, timeout_ms, cancelled, || {})
}

pub fn run_child_with_start<F: FnOnce()>(
    child: &mut std::process::Child,
    args: &[&str],
    timeout_ms: u64,
    cancelled: &AtomicBool,
    on_start: F,
) -> Result<String, GitMaintenanceError> {
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| GitMaintenanceError::Io("stdout pipe missing".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| GitMaintenanceError::Io("stderr pipe missing".into()))?;
    let out_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut stream = stdout;
        stream
            .read_to_end(&mut bytes)
            .map(|_| bytes)
            .map_err(|error| error.to_string())
    });
    let err_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut stream = stderr;
        stream
            .read_to_end(&mut bytes)
            .map(|_| bytes)
            .map_err(|error| error.to_string())
    });
    on_start();
    let deadline =
        std::time::Instant::now().checked_add(std::time::Duration::from_millis(timeout_ms));
    let mut terminal_error = None;
    let status = loop {
        if cancelled.load(Ordering::Acquire) {
            terminal_error = Some(GitMaintenanceError::Aborted);
            break None;
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(error) => {
                terminal_error = Some(GitMaintenanceError::Io(error.to_string()));
                break None;
            }
        }
        if timeout_ms > 0 && deadline.is_none_or(|end| std::time::Instant::now() >= end) {
            terminal_error = Some(GitMaintenanceError::TimedOut(format!(
                "git {} timed out",
                args.join(" ")
            )));
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let status = match status {
        Some(status) => status,
        None => {
            let kill_error = terminate_child(child).err();
            let wait_error = child.wait().err();
            let out_error = out_reader
                .join()
                .map_err(|_| "stdout reader panicked".to_owned())
                .and_then(|r| r)
                .err();
            let err_error = err_reader
                .join()
                .map_err(|_| "stderr reader panicked".to_owned())
                .and_then(|r| r)
                .err();
            if let Some(error) = kill_error.or(wait_error) {
                return Err(GitMaintenanceError::Io(error.to_string()));
            }
            if let Some(error) = out_error.or(err_error) {
                return Err(GitMaintenanceError::Io(error));
            }
            return Err(terminal_error.unwrap_or(GitMaintenanceError::Aborted));
        }
    };
    let out = out_reader
        .join()
        .map_err(|_| GitMaintenanceError::Io("stdout reader panicked".into()))?
        .map_err(GitMaintenanceError::Io)?;
    let err = err_reader
        .join()
        .map_err(|_| GitMaintenanceError::Io("stderr reader panicked".into()))?
        .map_err(GitMaintenanceError::Io)?;
    if !status.success() {
        return Err(GitMaintenanceError::Command(
            String::from_utf8_lossy(&err).trim().into(),
        ));
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}
