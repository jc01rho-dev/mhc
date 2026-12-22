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

    #[cfg(unix)]
    fn init_repo_with_worktree(
        root: &Path,
    ) -> (memory_core::git::GitMemoryRepo, ReflectionWorktree) {
        use memory_core::git::repo_types::GitMemoryRepoOptions;
        use std::process::Command;
        let repo_dir = root.join("repo");
        let repo = memory_core::git::GitMemoryRepo::new(GitMemoryRepoOptions::new(
            &repo_dir,
            "agent-parent",
        ))
        .expect("open repo");
        repo.init(None).expect("init repo");
        std::fs::create_dir_all(repo_dir.join("system")).expect("mkdir system");
        std::fs::write(repo_dir.join("system/base.md"), "base\n").expect("write base");
        assert!(
            Command::new("git")
                .args(["add", "-A"])
                .current_dir(&repo_dir)
                .status()
                .expect("git add")
                .success()
        );
        assert!(
            Command::new("git")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "-m",
                    "seed",
                ])
                .current_dir(&repo_dir)
                .status()
                .expect("git commit")
                .success()
        );
        let exec = memory_core::git::system_git_exec();
        let worktree = memory_core::reflection::create_reflection_worktree(
            &repo,
            "run-commit-test",
            &root.join("worktrees"),
            exec.as_ref(),
            None,
        )
        .expect("worktree");
        (repo, worktree)
    }

    #[cfg(unix)]
    #[test]
    fn commit_reflection_child_edits_stages_commits_and_attaches_parent_agent_id() {
        use std::process::Command;
        let root = tempfile::tempdir().expect("tempdir");
        let (_repo, worktree) = init_repo_with_worktree(root.path());
        let run_dir = root.path().join("run");
        std::fs::create_dir_all(&run_dir).expect("mkdir run");
        std::fs::write(
            run_dir.join(CHILD_COMMIT_MESSAGE_FILENAME),
            "feat(reflection): add fact\n\nAgent-ID: forged-child\n",
        )
        .expect("write commit message");
        let edited = worktree.dir.join("system/fact.md");
        std::fs::write(&edited, "fact\n").expect("write fact");
        // Emptying a tracked file deletes it and commits the deletion.
        let tracked = worktree.dir.join("system/base.md");
        std::fs::write(&tracked, "").expect("empty tracked");
        // A symlink to an empty file is never unlinked by `remove_if_emptied`.
        let empty_target = root.path().join("outside-empty.md");
        std::fs::write(&empty_target, "").expect("write empty target");
        let symlink_path = worktree.dir.join("link-empty.md");
        std::os::unix::fs::symlink(&empty_target, &symlink_path).expect("symlink");

        let result =
            commit_reflection_child_edits(&worktree, &run_dir, "agent-parent", "reflection")
                .expect("commit");
        assert_eq!(result, ChildEditsCommit::Committed);
        assert!(edited.exists());
        assert!(!tracked.exists(), "emptied tracked file must be removed");
        assert!(
            std::fs::symlink_metadata(&symlink_path).is_ok(),
            "symlink must not be removed by remove_if_emptied"
        );
        assert!(empty_target.exists());
        let log = Command::new("git")
            .args(["log", "-1", "--format=%B"])
            .current_dir(&worktree.dir)
            .output()
            .expect("git log");
        let message = String::from_utf8_lossy(&log.stdout);
        assert!(message.contains("feat(reflection): add fact"), "{message}");
        assert!(message.contains("Agent-ID: agent-parent"), "{message}");
        assert!(!message.contains("forged-child"), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn commit_reflection_child_edits_handles_default_message_empty_untracked_and_tampering() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_repo, worktree) = init_repo_with_worktree(root.path());
        let run_dir = root.path().join("run-default");
        std::fs::create_dir_all(&run_dir).expect("mkdir run");

        // An untracked empty file alone is removed and leaves nothing staged -> Untouched.
        let untracked_empty = worktree.dir.join("untracked-empty.md");
        std::fs::write(&untracked_empty, "").expect("write untracked empty");
        assert_eq!(
            commit_reflection_child_edits(&worktree, &run_dir, "agent-parent", "dream")
                .expect("untracked empty"),
            ChildEditsCommit::Untouched
        );
        assert!(!untracked_empty.exists());

        // Missing commit-message.txt falls back to `chore(<kind>): update memory`.
        std::fs::write(worktree.dir.join("system/default.md"), "new\n").expect("write default");
        assert_eq!(
            commit_reflection_child_edits(&worktree, &run_dir, "agent-parent", "dream")
                .expect("default commit"),
            ChildEditsCommit::Committed
        );
        let log = std::process::Command::new("git")
            .args(["log", "-1", "--format=%B"])
            .current_dir(&worktree.dir)
            .output()
            .expect("git log");
        let message = String::from_utf8_lossy(&log.stdout);
        assert!(
            message.starts_with("chore(dream): update memory"),
            "{message}"
        );
        assert!(message.contains("Agent-ID: agent-parent"), "{message}");

        // Clean worktree -> Untouched.
        assert_eq!(
            commit_reflection_child_edits(&worktree, &run_dir, "agent-parent", "dream")
                .expect("clean"),
            ChildEditsCommit::Untouched
        );

        // Tampering common config -> Untouched.
        std::fs::write(worktree.dir.join("system/tamper.md"), "tamper\n").expect("write tamper");
        let orig_config = std::fs::read_to_string(&worktree.common_config_path).ok();
        std::fs::write(&worktree.common_config_path, "[core]\n\ttampered = true\n")
            .expect("tamper common config");
        assert_eq!(
            commit_reflection_child_edits(&worktree, &run_dir, "agent-parent", "dream")
                .expect("tampered common config"),
            ChildEditsCommit::Untouched
        );
        if let Some(orig) = orig_config {
            std::fs::write(&worktree.common_config_path, orig).expect("restore common config");
        }

        // Tampering `.git` file -> Untouched without running git.
        std::fs::write(&worktree.git_file_path, "gitdir: /nonexistent\n").expect("tamper git file");
        assert_eq!(
            commit_reflection_child_edits(&worktree, &run_dir, "agent-parent", "dream")
                .expect("tampered git file"),
            ChildEditsCommit::Untouched
        );
    }
}
