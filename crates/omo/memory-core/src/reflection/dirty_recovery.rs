//! Settling a memory repository that was left with uncommitted edits, before a reflection spends a
//! model run on it (upstream mhc 38729f36fa, `dirty_recovery.rs`).
//!
//! Every legitimate writer of the memory repository commits at once, so an uncommitted change there
//! leaked: a child that wrote past its worktree, or a process that died between writing and
//! committing. Nothing else ever commits it, and the merge refuses a dirty repository, so every
//! reflection would be thrown away after its model run. A stale, valid leak is committed here and
//! anything else holds the run back before it costs a model call.

use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::git::{GitCommitAuthor, GitError, GitMemoryRepo};
use crate::locks::{
    AcquireLockOptions, CreateLockRecordOptions, create_lock_record, memory_writer_lock_path,
    with_lock,
};
use crate::memfs::frontmatter::parse_memory_file;
use crate::memfs::frontmatter_validation::describe_frontmatter_violation;
use crate::memfs::paths::is_memory_content_path;

/// How long a changed file must stay untouched before it counts as leaked: a person may be editing
/// a memory file by hand, and a fresh edit is theirs to commit.
pub const RECOVERY_AGE: Duration = Duration::from_secs(10 * 60);

const RECOVERY_MESSAGE: &str =
    "recover: commit leaked memory edits\n\nGenerated-By: memory recovery";
const LOCK_WAIT_MS: u64 = 5_000;

/// The state of the memory repository's working tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParentState {
    Clean,
    /// Leaked edits that were committed.
    Recovered {
        paths: Vec<String>,
    },
    /// Every changed path, when at least one of them cannot be recovered.
    Dirty {
        paths: Vec<String>,
    },
}

struct Change {
    path: String,
    /// A file that still holds content: not a deletion, rename, copy or merge conflict.
    content: bool,
    /// `HEAD` has this path, so its committed version decides whether it may be rewritten.
    in_head: bool,
}

/// Commits leaked edits that are stale and valid and reports the rest. Either every change is
/// committed or none is: a partial commit could not unblock a reflection.
pub fn settle_parent(
    repo: &GitMemoryRepo,
    locks_directory: &Path,
    author: &GitCommitAuthor,
    now: SystemTime,
) -> Result<ParentState, String> {
    if changes(repo)?.is_empty() {
        return Ok(ParentState::Clean);
    }
    let record = create_lock_record("memory-dirty-recovery", CreateLockRecordOptions::default())
        .map_err(|error| error.to_string())?;
    let options = AcquireLockOptions {
        wait_timeout_ms: Some(LOCK_WAIT_MS),
        ..Default::default()
    };
    with_lock(
        &memory_writer_lock_path(locks_directory),
        &record,
        &options,
        // A writer may have committed, or added a change, while the lock was free; taking it also
        // undid converted line endings.
        || settle_locked(repo, author, now),
    )
    .map_err(|error| match error {
        crate::locks::WithLockError::User(error) => error,
        crate::locks::WithLockError::Acquire(error) => error.to_string(),
    })
}

fn settle_locked(
    repo: &GitMemoryRepo,
    author: &GitCommitAuthor,
    now: SystemTime,
) -> Result<ParentState, String> {
    let pending = changes(repo)?;
    if pending.is_empty() {
        return Ok(ParentState::Clean);
    }
    let paths: Vec<String> = pending.iter().map(|change| change.path.clone()).collect();
    if !pending.iter().all(|change| recoverable(repo, change, now)) {
        return Ok(ParentState::Dirty { paths });
    }
    let mut add = vec!["add", "--"];
    add.extend(paths.iter().map(String::as_str));
    git(repo, &add)?;
    // Staging can cancel out: a staged edit that the file on disk had already undone.
    if changes(repo)?.is_empty() {
        return Ok(ParentState::Clean);
    }
    match repo.commit_prepared(&paths, RECOVERY_MESSAGE, author) {
        Ok(_) => Ok(ParentState::Recovered { paths }),
        Err(error) => {
            let mut reset = vec!["reset", "-q", "--"];
            reset.extend(paths.iter().map(String::as_str));
            git(repo, &reset)?;
            match error {
                // The commit checks refused the content: it stays for a person to look at.
                GitError::Secret(_) | GitError::Command { .. } => Ok(ParentState::Dirty { paths }),
                other => Err(other.to_string()),
            }
        }
    }
}

fn git(repo: &GitMemoryRepo, args: &[&str]) -> Result<String, String> {
    let result = repo
        .exec()
        .run_in(&repo.dir, args)
        .map_err(|error| error.to_string())?;
    if result.code != 0 {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            result.stderr.trim()
        ));
    }
    Ok(result.stdout)
}

fn changes(repo: &GitMemoryRepo) -> Result<Vec<Change>, String> {
    let status = git(
        repo,
        &["status", "--porcelain", "-z", "--untracked-files=all"],
    )?;
    let mut records = status.split('\0').filter(|record| !record.is_empty());
    let mut changes = Vec::new();
    while let Some(record) = records.next() {
        let (Some(codes), Some(path)) = (record.get(..2), record.get(3..)) else {
            return Err(format!("unreadable git status record: {record}"));
        };
        let moved = codes.contains(['R', 'C']);
        let content = !moved && !codes.contains(['D', 'U']) && codes != "AA";
        changes.push(Change {
            path: path.to_owned(),
            content,
            // Untracked and added paths are new; so is the destination of a rename or copy.
            in_head: !moved && codes != "??" && !codes.contains('A'),
        });
        // A rename or copy is followed by the path it came from.
        if moved && let Some(from) = records.next() {
            changes.push(Change {
                path: from.to_owned(),
                content: false,
                in_head: true,
            });
        }
    }
    Ok(changes)
}

/// Whether `change` is a regular memory file that has not been touched for [`RECOVERY_AGE`], passes
/// the frontmatter contract and does not rewrite a `read_only` block.
fn recoverable(repo: &GitMemoryRepo, change: &Change, now: SystemTime) -> bool {
    if !change.content || !is_memory_content_path(&change.path) {
        return false;
    }
    let mut target = repo.dir.clone();
    let mut metadata = None;
    for component in Path::new(&change.path).components() {
        target.push(component);
        match std::fs::symlink_metadata(&target) {
            Ok(found) if !found.file_type().is_symlink() => metadata = Some(found),
            _ => return false,
        }
    }
    let stale = metadata
        .filter(std::fs::Metadata::is_file)
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age >= RECOVERY_AGE);
    if !stale {
        return false;
    }
    // Fail closed: a committed version that cannot be read or parsed may be `read_only`.
    let locked = change.in_head
        && repo
            .show("HEAD", &change.path)
            .ok()
            .and_then(|committed| parse_memory_file(&committed).ok())
            .is_none_or(|file| file.frontmatter.read_only.as_deref() == Some("true"));
    !locked
        && std::fs::read_to_string(&target)
            .is_ok_and(|text| describe_frontmatter_violation(&text).is_none())
}

#[cfg(test)]
#[path = "dirty_recovery_tests.rs"]
mod tests;
