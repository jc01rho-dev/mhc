//! The parent stages and commits what a reflection or dream child left in its worktree.
//!
//! A reflection or dream child runs with file tools only (omo #16172): no shell, so no git. The
//! parent stages and commits what it left in its worktree before the completion gate validates
//! the run. An emptied file is never a deletion (#16207): an existing one gets its text back, a new
//! one is left out. The message is the child's; the Agent-ID trailer is the parent's to state. A
//! clean worktree, or one whose git administration files the child changed, is left untouched so
//! the completion gate decides it: no git command runs against a tampered worktree.

use memory_core::git::exec::{GitExecOptions, GitExecResult};
use memory_core::memfs::quote_unsafe_description;
use memory_core::reflection::worktree::ReflectionWorktree;
use std::io::Read;
use std::path::Path;

/// Name of the file the child writes its commit message into, under the run directory.
pub const CHILD_COMMIT_MESSAGE_FILENAME: &str = "commit-message.txt";
/// Where a child writes the message when it takes the variable, or the file's name, for a path in its worktree.
const MISPLACED_MESSAGE_FILENAMES: [&str; 3] = [
    CHILD_COMMIT_MESSAGE_FILENAME,
    "COMMIT_MESSAGE_PATH",
    "$COMMIT_MESSAGE_PATH",
];
const GIT_TIMEOUT_MS: u64 = 30_000;
const MAX_MESSAGE_CHARS: usize = 16 * 1024;
/// Enough bytes for `MAX_MESSAGE_CHARS` characters of any width.
const MAX_MESSAGE_BYTES: u64 = 4 * 16 * 1024;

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
/// to `chore(<kind>): update memory`, and so does one the child left as anything but a file), any `Agent-ID:` line the child wrote is dropped and the
/// parent's own `Agent-ID: <agent_id>` trailer is added.
pub fn commit_reflection_child_edits(
    worktree: &ReflectionWorktree,
    run_dir: &Path,
    agent_id: &str,
    kind: &str,
    target_doc: Option<&str>,
) -> Result<ChildEditsCommit, String> {
    if git_administration_changed(worktree) {
        return Ok(ChildEditsCommit::Untouched);
    }
    match std::fs::read(
        run_dir.join(crate::child_write_confinement::CHILD_CONFINEMENT_LOADED_FILENAME),
    ) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(failed(
                "the child's guard",
                "it was not in force, so none of this run's edits are kept",
            ));
        }
        Err(error) => return Err(error.to_string()),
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
    let misplaced = take_misplaced_message(&worktree.dir, &paths, target_doc.is_some())?;
    let mut emptied: Vec<String> = Vec::new();
    for entry in &paths {
        if settle_edit(&worktree.dir.join(&entry.path), &entry.path, entry.is_new)?
            == SettledEdit::Emptied
        {
            emptied.push(entry.path.clone());
        }
    }
    if !emptied.is_empty() {
        let mut args = vec!["--literal-pathspecs", "checkout", "-q", "HEAD", "--"];
        args.extend(emptied.iter().map(String::as_str));
        let restored = git(worktree, &args, None)?;
        if restored.code != 0 {
            return Ok(failed("git checkout", &restored.stderr));
        }
    }
    if !misplaced.1.is_empty() {
        let mut args = vec!["--literal-pathspecs", "checkout", "-q", "HEAD", "--"];
        args.extend(misplaced.1.iter().map(String::as_str));
        let restored = git(worktree, &args, None)?;
        if restored.code != 0 {
            return Ok(failed("git checkout", &restored.stderr));
        }
    }
    let added = git(worktree, &["add", "-A", "--", "."], None)?;
    if added.code != 0 {
        return Ok(failed("git add", &added.stderr));
    }
    let staged = git(worktree, &["diff", "--cached", "--quiet"], None)?;
    if staged.code == 0 {
        return Ok(ChildEditsCommit::Untouched);
    }
    let message = match child_message(run_dir, kind, &misplaced.0) {
        Ok(message) => message,
        Err(error) => return Ok(failed("reading commit-message.txt", &error)),
    };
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

/// A file the child replaced with a directory or link, or made unreadable, counts as changed: the completion gate
/// then rejects the run, where an error here would leave it unsettled.
fn git_administration_changed(worktree: &ReflectionWorktree) -> bool {
    let linked = std::fs::symlink_metadata(&worktree.git_file_path)
        .is_ok_and(|metadata| metadata.file_type().is_symlink());
    linked
        || !holds(
            &worktree.git_file_path,
            Some(worktree.git_file_snapshot.as_str()),
        )
        || !holds(
            &worktree.common_config_path,
            worktree.common_config_snapshot.as_deref(),
        )
}

/// Whether `path` is a file holding exactly `expected`, or is missing when nothing is expected.
fn holds(path: &Path, expected: Option<&str>) -> bool {
    match std::fs::metadata(path) {
        Ok(metadata) => expected.is_some_and(|expected| {
            metadata.is_file()
                && metadata.len() == expected.len() as u64
                && std::fs::read(path).is_ok_and(|bytes| bytes == expected.as_bytes())
        }),
        Err(error) => expected.is_none() && error.kind() == std::io::ErrorKind::NotFound,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PorcelainPath {
    path: String,
    is_new: bool,
}

/// The paths a porcelain v1 `-z` status reports; a rename or copy entry carries its source path as
/// the next field, which is skipped.
fn porcelain_paths(stdout: &str) -> Vec<PorcelainPath> {
    let fields: Vec<&str> = stdout.split('\0').collect();
    let mut paths = Vec::new();
    let mut index = 0usize;
    while index < fields.len() {
        let field = fields[index];
        if field.len() >= 4 {
            paths.push(PorcelainPath {
                path: field[3..].to_owned(),
                is_new: field.starts_with("??") || field.starts_with('A'),
            });
            if field.starts_with('R') || field.starts_with('C') {
                index += 1;
            }
        }
        index += 1;
    }
    paths
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettledEdit {
    Kept,
    Emptied,
}

fn settle_edit(file: &Path, path: &str, is_new: bool) -> Result<SettledEdit, String> {
    let metadata = match std::fs::symlink_metadata(file) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(SettledEdit::Kept),
        Err(error) => return Err(format!("{}: {error}", file.display())),
    };
    if !metadata.is_file() {
        return Ok(SettledEdit::Kept);
    }
    if metadata.len() == 0 {
        if !is_new {
            return Ok(SettledEdit::Emptied);
        }
        std::fs::remove_file(file).map_err(|error| format!("{}: {error}", file.display()))?;
        return Ok(SettledEdit::Kept);
    }
    if !path.ends_with(".md") {
        return Ok(SettledEdit::Kept);
    }
    let bytes = std::fs::read(file).map_err(|error| format!("{}: {error}", file.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    if let Some(quoted) = quote_unsafe_description(&text) {
        std::fs::write(file, quoted).map_err(|error| format!("{}: {error}", file.display()))?;
    }
    Ok(SettledEdit::Kept)
}

/// Takes message files out of the worktree root. Answers the text this run wrote; one an earlier
/// run committed is stale. With `keep_committed` a committed one stays, and `restore` names it
/// when this run changed it.
fn take_misplaced_message(
    dir: &Path,
    edits: &[PorcelainPath],
    keep_committed: bool,
) -> Result<(String, Vec<String>), String> {
    let mut message = String::new();
    let mut restore = Vec::new();
    for name in MISPLACED_MESSAGE_FILENAMES {
        let file = dir.join(name);
        let edit = edits.iter().find(|entry| entry.path == name);
        let metadata = match std::fs::symlink_metadata(&file) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if keep_committed && edit.is_some_and(|entry| !entry.is_new) {
                    restore.push(name.to_owned());
                }
                continue;
            }
            Err(error) => return Err(format!("{}: {error}", file.display())),
        };
        if !metadata.is_file() {
            continue;
        }
        if edit.is_some() && message.is_empty() {
            let mut bytes = Vec::new();
            read_bounded(&file, &mut bytes)
                .map_err(|error| format!("{}: {error}", file.display()))?;
            message = String::from_utf8_lossy(&bytes).into_owned();
        }
        if !keep_committed || edit.is_some_and(|entry| entry.is_new) {
            std::fs::remove_file(&file).map_err(|error| format!("{}: {error}", file.display()))?;
        } else if edit.is_some() {
            restore.push(name.to_owned());
        }
    }
    Ok((message, restore))
}

fn read_bounded(path: &Path, bytes: &mut Vec<u8>) -> std::io::Result<()> {
    std::fs::File::open(path)?
        .take(MAX_MESSAGE_BYTES)
        .read_to_end(bytes)
        .map(|_| ())
}

fn child_message(run_dir: &Path, kind: &str, misplaced: &str) -> Result<String, String> {
    let path = run_dir.join(CHILD_COMMIT_MESSAGE_FILENAME);
    let mut written = Vec::new();
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => {
            read_bounded(&path, &mut written).map_err(|error| error.to_string())?;
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    let written = if written.is_empty() {
        misplaced.as_bytes().to_vec()
    } else {
        written
    };
    let written = String::from_utf8_lossy(&written);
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
                PorcelainPath {
                    path: "system/a.md".to_owned(),
                    is_new: false,
                },
                PorcelainPath {
                    path: "notes/new.md".to_owned(),
                    is_new: false,
                },
                PorcelainPath {
                    path: "system/b.md".to_owned(),
                    is_new: true,
                },
            ]
        );
    }

    #[test]
    fn a_missing_commit_message_falls_back_to_a_chore_subject() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            child_message(dir.path(), "dream", "").unwrap(),
            "chore(dream): update memory\n"
        );
    }

    #[test]
    fn a_commit_message_that_is_no_file_falls_back_and_invalid_utf8_is_kept_readable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CHILD_COMMIT_MESSAGE_FILENAME);
        std::fs::create_dir(&path).unwrap();
        assert_eq!(
            child_message(dir.path(), "dream", "").unwrap(),
            "chore(dream): update memory\n"
        );
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, b"feat: add \xff fact\n").unwrap();
        assert_eq!(
            child_message(dir.path(), "dream", "").unwrap(),
            "feat: add \u{fffd} fact\n"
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
            child_message(dir.path(), "reflection", "").unwrap(),
            "feat(reflection): record the stub fact\n\nUpdates:\n- add the fact\n"
        );
    }

    #[cfg(unix)]
    fn init_repo_with_seed(
        root: &Path,
        seed: &[(&str, &str)],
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
        for (path, content) in seed {
            let file = repo_dir.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).expect("mkdir seed parent");
            std::fs::write(file, content).expect("write seed");
        }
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
    fn init_repo_with_worktree(
        root: &Path,
    ) -> (memory_core::git::GitMemoryRepo, ReflectionWorktree) {
        init_repo_with_seed(root, &[])
    }

    #[cfg(unix)]
    fn guarded_run_dir(root: &Path) -> std::path::PathBuf {
        let run_dir = root.join("run");
        std::fs::create_dir_all(&run_dir).expect("mkdir run");
        std::fs::write(
            run_dir.join(crate::child_write_confinement::CHILD_CONFINEMENT_LOADED_FILENAME),
            "",
        )
        .expect("guard marker");
        run_dir
    }

    #[cfg(unix)]
    fn git_output(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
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
            run_dir.join(crate::child_write_confinement::CHILD_CONFINEMENT_LOADED_FILENAME),
            "",
        )
        .expect("guard marker");
        std::fs::write(
            run_dir.join(CHILD_COMMIT_MESSAGE_FILENAME),
            "feat(reflection): add fact\n\nAgent-ID: forged-child\n",
        )
        .expect("write commit message");
        let edited = worktree.dir.join("system/fact.md");
        std::fs::write(&edited, "fact\n").expect("write fact");
        // Emptying a tracked file restores its text; it is never a deletion (#16207).
        let tracked = worktree.dir.join("system/base.md");
        std::fs::write(&tracked, "").expect("empty tracked");
        // An emptied new file is left out of the commit.
        let new_empty = worktree.dir.join("system/blank-new.md");
        std::fs::write(&new_empty, "").expect("write new empty");
        // A symlink to an empty file is never unlinked by `settle_edit`.
        let empty_target = root.path().join("outside-empty.md");
        std::fs::write(&empty_target, "").expect("write empty target");
        let symlink_path = worktree.dir.join("link-empty.md");
        std::os::unix::fs::symlink(&empty_target, &symlink_path).expect("symlink");

        let result =
            commit_reflection_child_edits(&worktree, &run_dir, "agent-parent", "reflection", None)
                .expect("commit");
        assert_eq!(result, ChildEditsCommit::Committed);
        assert!(edited.exists());
        assert_eq!(
            std::fs::read_to_string(&tracked).expect("restored tracked"),
            "base\n",
            "emptied tracked file gets its text back"
        );
        assert!(!new_empty.exists(), "emptied new file is left out");
        assert!(
            std::fs::symlink_metadata(&symlink_path).is_ok(),
            "symlink must not be removed by settle_edit"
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
        std::fs::write(
            run_dir.join(crate::child_write_confinement::CHILD_CONFINEMENT_LOADED_FILENAME),
            "",
        )
        .expect("guard marker");

        // An untracked empty file alone is removed and leaves nothing staged -> Untouched.
        let untracked_empty = worktree.dir.join("untracked-empty.md");
        std::fs::write(&untracked_empty, "").expect("write untracked empty");
        assert_eq!(
            commit_reflection_child_edits(&worktree, &run_dir, "agent-parent", "dream", None)
                .expect("untracked empty"),
            ChildEditsCommit::Untouched
        );
        assert!(!untracked_empty.exists());

        // Missing commit-message.txt falls back to `chore(<kind>): update memory`.
        std::fs::write(worktree.dir.join("system/default.md"), "new\n").expect("write default");
        assert_eq!(
            commit_reflection_child_edits(&worktree, &run_dir, "agent-parent", "dream", None)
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
            commit_reflection_child_edits(&worktree, &run_dir, "agent-parent", "dream", None)
                .expect("clean"),
            ChildEditsCommit::Untouched
        );

        // Tampering common config -> Untouched.
        std::fs::write(worktree.dir.join("system/tamper.md"), "tamper\n").expect("write tamper");
        let orig_config = std::fs::read_to_string(&worktree.common_config_path).ok();
        std::fs::write(&worktree.common_config_path, "[core]\n\ttampered = true\n")
            .expect("tamper common config");
        assert_eq!(
            commit_reflection_child_edits(&worktree, &run_dir, "agent-parent", "dream", None)
                .expect("tampered common config"),
            ChildEditsCommit::Untouched
        );
        if let Some(orig) = orig_config {
            std::fs::write(&worktree.common_config_path, orig).expect("restore common config");
        }

        // Tampering `.git` file -> Untouched without running git.
        std::fs::write(&worktree.git_file_path, "gitdir: /nonexistent\n").expect("tamper git file");
        assert_eq!(
            commit_reflection_child_edits(&worktree, &run_dir, "agent-parent", "dream", None)
                .expect("tampered git file"),
            ChildEditsCommit::Untouched
        );

        // A `.git` that is no longer a file, or not UTF-8, is tampering too, never an error.
        std::fs::write(&worktree.git_file_path, b"gitdir: \xff\n").expect("binary git file");
        assert_eq!(
            commit_reflection_child_edits(&worktree, &run_dir, "agent-parent", "dream", None)
                .expect("binary git file"),
            ChildEditsCommit::Untouched
        );
        std::fs::remove_file(&worktree.git_file_path).expect("remove git file");
        std::fs::create_dir(&worktree.git_file_path).expect("git directory");
        assert_eq!(
            commit_reflection_child_edits(&worktree, &run_dir, "agent-parent", "dream", None)
                .expect("git directory"),
            ChildEditsCommit::Untouched
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_description_strict_yaml_would_misread_is_quoted_before_commit() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_repo, worktree) = init_repo_with_worktree(root.path());
        let run_dir = guarded_run_dir(root.path());
        std::fs::write(
            worktree.dir.join("system/brief.md"),
            "---\ndescription: Release work - brief: step-1 objective\n---\nlearned\n",
        )
        .expect("write brief");
        assert_eq!(
            commit_reflection_child_edits(&worktree, &run_dir, "agent-test", "reflection", None)
                .expect("commit"),
            ChildEditsCommit::Committed
        );
        assert_eq!(
            git_output(&worktree.dir, &["show", "HEAD:system/brief.md"]),
            "---\ndescription: \"Release work - brief: step-1 objective\"\n---\nlearned\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_child_without_a_guard_marker_keeps_no_edits() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_repo, worktree) = init_repo_with_worktree(root.path());
        let run_dir = root.path().join("unguarded");
        std::fs::create_dir_all(&run_dir).expect("mkdir run");
        std::fs::write(worktree.dir.join("system/brief.md"), "learned\n").expect("write brief");
        let result =
            commit_reflection_child_edits(&worktree, &run_dir, "agent-test", "reflection", None)
                .expect("commit");
        assert!(matches!(result, ChildEditsCommit::Failed(_)));
        assert_eq!(
            git_output(&worktree.dir, &["rev-parse", "HEAD"]).trim(),
            worktree.base_commit_sha
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_message_written_into_the_worktree_is_the_commit_message_and_never_committed() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_repo, worktree) = init_repo_with_worktree(root.path());
        let run_dir = guarded_run_dir(root.path());
        std::fs::write(worktree.dir.join("system/brief.md"), "learned\n").expect("write brief");
        std::fs::write(
            worktree.dir.join("commit-message.txt"),
            "feat(reflection): add the brief\n",
        )
        .expect("write message");
        assert_eq!(
            commit_reflection_child_edits(&worktree, &run_dir, "agent-test", "reflection", None)
                .expect("commit"),
            ChildEditsCommit::Committed
        );
        assert_eq!(
            git_output(&worktree.dir, &["log", "-1", "--format=%s"]).trim(),
            "feat(reflection): add the brief"
        );
        assert_eq!(
            git_output(&worktree.dir, &["diff", "--name-status", "HEAD~1", "HEAD"]).trim(),
            "A\tsystem/brief.md"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_targeted_dream_restores_a_deleted_committed_message_file() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_repo, worktree) = init_repo_with_seed(
            root.path(),
            &[("commit-message.txt", "fix(dream): an older run\n")],
        );
        let run_dir = guarded_run_dir(root.path());
        std::fs::remove_file(worktree.dir.join("commit-message.txt")).expect("delete message");
        std::fs::write(
            run_dir.join(CHILD_COMMIT_MESSAGE_FILENAME),
            "chore(dream): maintain the target\n",
        )
        .expect("write run message");
        std::fs::write(worktree.dir.join("system/target.md"), "changed\n").expect("write target");
        assert_eq!(
            commit_reflection_child_edits(
                &worktree,
                &run_dir,
                "agent-test",
                "dream",
                Some("system/target.md")
            )
            .expect("commit"),
            ChildEditsCommit::Committed
        );
        assert_eq!(
            git_output(&worktree.dir, &["show", "HEAD:commit-message.txt"]),
            "fix(dream): an older run\n"
        );
        assert_eq!(
            std::fs::read_to_string(worktree.dir.join("commit-message.txt"))
                .expect("restored message"),
            "fix(dream): an older run\n"
        );
        assert_eq!(
            git_output(&worktree.dir, &["diff", "--name-status", "HEAD~1", "HEAD"]).trim(),
            "A\tsystem/target.md"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_targeted_dream_keeps_a_committed_message_file_but_uses_its_new_text() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_repo, worktree) = init_repo_with_seed(
            root.path(),
            &[("commit-message.txt", "fix(dream): an older run\n")],
        );
        let run_dir = guarded_run_dir(root.path());
        std::fs::write(
            worktree.dir.join("commit-message.txt"),
            "chore(dream): maintain the target\n",
        )
        .expect("write message");
        std::fs::write(worktree.dir.join("system/target.md"), "changed\n").expect("write target");
        assert_eq!(
            commit_reflection_child_edits(
                &worktree,
                &run_dir,
                "agent-test",
                "dream",
                Some("system/target.md")
            )
            .expect("commit"),
            ChildEditsCommit::Committed
        );
        assert_eq!(
            git_output(&worktree.dir, &["log", "-1", "--format=%s"]).trim(),
            "chore(dream): maintain the target"
        );
        assert_eq!(
            git_output(&worktree.dir, &["show", "HEAD:commit-message.txt"]),
            "fix(dream): an older run\n"
        );
    }
}
