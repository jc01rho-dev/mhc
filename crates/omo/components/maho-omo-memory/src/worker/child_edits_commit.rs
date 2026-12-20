//! The parent stages and commits what a reflection or dream child left in its worktree.
//!
//! A reflection or dream child runs with file tools only (omo #16172): no shell, so no git. The
//! parent stages and commits what it left in its worktree before the completion gate validates
//! the run. An emptied file is the child's deletion, since no file tool can remove one. The
//! message is the child's; the Agent-ID trailer is the parent's to state. A clean worktree, or one
//! whose git administration files the child changed, is left untouched so the completion gate
//! decides it: no git command runs against a tampered worktree.

use memory_core::git::exec::{GitExecOptions, GitExecResult};
use memory_core::reflection::worktree::ReflectionWorktree;
use std::path::Path;

/// Name of the file the child writes its commit message into, under the run directory.
pub const CHILD_COMMIT_MESSAGE_FILENAME: &str = "commit-message.txt";
const GIT_TIMEOUT_MS: u64 = 30_000;
const MAX_MESSAGE_CHARS: usize = 16 * 1024;

/// What [`commit_reflection_child_edits`] did with the child's edits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildEditsCommit {
    Untouched,
    Committed,
    Failed(String),
}

/// Stage and commit the child's edits in its worktree, or report why that failed.
///
/// The message is read from `commit-message.txt` in the run directory (a missing one falls back
/// to `chore(<kind>): update memory`), any `Agent-ID:` line the child wrote is dropped and the
/// parent's own `Agent-ID: <agent_id>` trailer is added.
pub fn commit_reflection_child_edits(
    worktree: &ReflectionWorktree,
    run_dir: &Path,
    agent_id: &str,
    kind: &str,
) -> Result<ChildEditsCommit, String> {
    if git_administration_changed(worktree)? {
        return Ok(ChildEditsCommit::Untouched);
    }
    let status = git(
        worktree,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        None,
    )?;
    if status.code != 0 {
        return Ok(failed("git status", &status.stderr));
    }
    let paths = porcelain_paths(&status.stdout);
    if paths.is_empty() {
        return Ok(ChildEditsCommit::Untouched);
    }
    for path in &paths {
        remove_if_emptied(&worktree.dir.join(path))?;
    }
    let added = git(worktree, &["add", "-A", "--", "."], None)?;
    if added.code != 0 {
        return Ok(failed("git add", &added.stderr));
    }
    let staged = git(worktree, &["diff", "--cached", "--quiet"], None)?;
    if staged.code == 0 {
        return Ok(ChildEditsCommit::Untouched);
    }
    let message = child_message(run_dir, kind)?;
    let trailer = format!("Agent-ID: {agent_id}");
    let committed = git(
        worktree,
        &["commit", "-q", "-F", "-", "--trailer", trailer.as_str()],
        Some(&message),
    )?;
    if committed.code != 0 {
        let detail = if committed.stderr.trim().is_empty() {
            committed.stdout.as_str()
        } else {
            committed.stderr.as_str()
        };
        return Ok(failed("git commit", detail));
    }
    Ok(ChildEditsCommit::Committed)
}

fn git(
    worktree: &ReflectionWorktree,
    argv: &[&str],
    stdin: Option<&str>,
) -> Result<GitExecResult, String> {
    let argv: Vec<String> = argv.iter().map(|arg| (*arg).to_owned()).collect();
    let options = GitExecOptions {
        cwd: worktree.dir.clone(),
        timeout_ms: GIT_TIMEOUT_MS,
        stdin: stdin.map(|text| text.as_bytes().to_vec()),
        ..GitExecOptions::default()
    };
    worktree
        .exec
        .run(&argv, &options)
        .map_err(|error| format!("git: {error}"))
}

fn git_administration_changed(worktree: &ReflectionWorktree) -> Result<bool, String> {
    let git_file = read_optional(&worktree.git_file_path)?;
    let common_config = read_optional(&worktree.common_config_path)?;
    Ok(
        git_file.as_deref() != Some(worktree.git_file_snapshot.as_str())
            || common_config != worktree.common_config_snapshot,
    )
}

fn read_optional(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// The paths a porcelain v1 `-z` status reports; a rename or copy entry carries its source path as
/// the next field, which is skipped.
fn porcelain_paths(stdout: &str) -> Vec<String> {
    let fields: Vec<&str> = stdout.split('\0').collect();
    let mut paths = Vec::new();
    let mut index = 0usize;
    while index < fields.len() {
        let field = fields[index];
        if field.len() >= 4 {
            paths.push(field[3..].to_owned());
            if field.starts_with('R') || field.starts_with('C') {
                index += 1;
            }
        }
        index += 1;
    }
    paths
}

fn remove_if_emptied(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.len() == 0 => {
            std::fs::remove_file(path).map_err(|error| format!("{}: {error}", path.display()))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

fn child_message(run_dir: &Path, kind: &str) -> Result<String, String> {
    let written = match std::fs::read_to_string(run_dir.join(CHILD_COMMIT_MESSAGE_FILENAME)) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("commit-message.txt: {error}")),
    };
    let truncated: String = written.chars().take(MAX_MESSAGE_CHARS).collect();
    let normalized = truncated.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized
        .lines()
        .filter(|line| !line.trim().to_ascii_lowercase().starts_with("agent-id:"))
        .collect();
    let message = lines.join("\n");
    let message = message.trim();
    if message.is_empty() {
        Ok(format!("chore({kind}): update memory\n"))
    } else {
        Ok(format!("{message}\n"))
    }
}

fn failed(step: &str, stderr: &str) -> ChildEditsCommit {
    ChildEditsCommit::Failed(format!(
        "{step} failed while committing the child's edits: {}",
        stderr.trim()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_paths_skip_a_rename_sources_field() {
        let stdout = " M system/a.md\0R  notes/new.md\0notes/old.md\0?? system/b.md\0";
        assert_eq!(
            porcelain_paths(stdout),
            vec![
                "system/a.md".to_owned(),
                "notes/new.md".to_owned(),
                "system/b.md".to_owned(),
            ]
        );
    }

    #[test]
    fn a_missing_commit_message_falls_back_to_a_chore_subject() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            child_message(dir.path(), "dream").unwrap(),
            "chore(dream): update memory\n"
        );
    }

    #[test]
    fn a_child_written_agent_id_trailer_is_dropped_and_the_rest_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(CHILD_COMMIT_MESSAGE_FILENAME),
            "feat(reflection): record the stub fact\r\n\r\nUpdates:\r\n- add the fact\r\nAgent-ID: forged\r\n",
        )
        .unwrap();
        assert_eq!(
            child_message(dir.path(), "reflection").unwrap(),
            "feat(reflection): record the stub fact\n\nUpdates:\n- add the fact\n"
        );
    }
}
