use std::fs;
use std::path::Path;
use std::process::Command;

use pretty_assertions::assert_eq;

use super::super::errors::GitError;
use super::super::exec::GitExecResult;
use super::super::repo::GitMemoryRepo;
use super::super::repo_types::{GitSeedFile, InitializeGitRepoOptions};
use super::{KeptWorktreeSwapReason, recover_stranded_worktree_swaps};

/// Above every real pid limit, so no process ever answers for it.
const DEAD_PID: u32 = 2_147_483_646;
const ID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
const NOTE: &str = "---\ndescription: Note\n---\nbody\n";

fn repo_with(path: &str) -> (tempfile::TempDir, GitMemoryRepo) {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = GitMemoryRepo::open(temp.path(), "agent-one").expect("repo");
    repo.init(Some(InitializeGitRepoOptions {
        seed_files: vec![GitSeedFile {
            relative_path: path.into(),
            content: NOTE.into(),
        }],
        ..Default::default()
    }))
    .expect("init");
    (temp, repo)
}

/// Leaves `dir/name` the way a writer that died right after moving it aside does.
fn strand_moved(dir: &Path, name: &str, pid: u32) -> std::path::PathBuf {
    let moved = dir.join(format!(".{name}.omo-moved-{pid}-{ID}"));
    fs::rename(dir.join(name), &moved).expect("move aside");
    moved
}

fn run_git(dir: &Path) -> impl Fn(&[String]) -> Result<GitExecResult, GitError> {
    move |argv: &[String]| {
        let output = Command::new("git").args(argv).current_dir(dir).output()?;
        Ok(GitExecResult {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            termination: None,
        })
    }
}

#[test]
fn an_interrupted_swap_does_not_block_the_next_write() {
    let (temp, repo) = repo_with("note.md");
    let moved = strand_moved(temp.path(), "note.md", DEAD_PID);
    let temporary = temp.path().join(format!(".note.md.omo-{DEAD_PID}-{ID}"));
    fs::write(&temporary, "half written").expect("temporary");

    repo.clean_check().expect("clean after recovery");

    assert_eq!(
        fs::read_to_string(temp.path().join("note.md")).expect("restored"),
        NOTE
    );
    assert!(!moved.exists());
    assert!(!temporary.exists());
}

#[cfg(unix)]
#[test]
fn a_c_quoted_debris_path_is_decoded_and_restored() {
    let name = "say \"hi\".md";
    let (temp, repo) = repo_with(name);
    let moved = strand_moved(temp.path(), name, DEAD_PID);

    repo.clean_check().expect("clean after recovery");

    assert_eq!(
        fs::read_to_string(temp.path().join(name)).expect("restored"),
        NOTE
    );
    assert!(!moved.exists());
}

#[test]
fn a_live_writers_swap_is_left_alone_and_reported() {
    let (temp, repo) = repo_with("note.md");
    // This process's own pid is never proven dead.
    let moved = strand_moved(temp.path(), "note.md", std::process::id());

    let error = repo.clean_check().expect_err("kept debris");

    let GitError::StrandedWorktreeSwap(stranded) = error else {
        panic!("unexpected error: {error}");
    };
    assert_eq!(stranded.kept.len(), 1);
    assert_eq!(stranded.kept[0].reason, KeptWorktreeSwapReason::OwnerAlive);
    assert_eq!(stranded.kept[0].pids, vec![std::process::id()]);
    assert!(moved.exists());
    assert!(!temp.path().join("note.md").exists());
}

#[test]
fn content_git_does_not_have_is_never_deleted() {
    let (temp, repo) = repo_with("note.md");
    let moved = strand_moved(temp.path(), "note.md", DEAD_PID);
    fs::write(&moved, "only copy\n").expect("unsaved bytes");
    fs::write(temp.path().join("note.md"), NOTE).expect("target in place");
    let porcelain = repo.status(&[] as &[&str]).expect("status");

    let recovery =
        recover_stranded_worktree_swaps(temp.path(), &run_git(temp.path()), &porcelain, &|_| {
            Some(Vec::new())
        })
        .expect("recovery");

    assert_eq!(recovery.kept.len(), 1);
    assert_eq!(
        recovery.kept[0].reason,
        KeptWorktreeSwapReason::ContentNotInGit
    );
    assert_eq!(fs::read_to_string(&moved).expect("kept"), "only copy\n");
}

#[test]
fn nothing_is_touched_while_another_process_uses_the_repository() {
    let (temp, repo) = repo_with("note.md");
    let moved = strand_moved(temp.path(), "note.md", DEAD_PID);
    let porcelain = repo.status(&[] as &[&str]).expect("status");

    let recovery =
        recover_stranded_worktree_swaps(temp.path(), &run_git(temp.path()), &porcelain, &|_| {
            Some(vec![42])
        })
        .expect("recovery");

    assert_eq!(recovery.kept[0].reason, KeptWorktreeSwapReason::RepoInUse);
    assert!(moved.exists());
}

#[test]
fn a_reservation_no_writer_can_be_named_for_is_kept_when_the_host_cannot_answer() {
    let (temp, repo) = repo_with("note.md");
    fs::remove_file(temp.path().join("note.md")).expect("remove");
    fs::create_dir(temp.path().join("note.md")).expect("reservation");
    fs::write(temp.path().join("note.md/.omo-reservation"), ID).expect("marker");
    let porcelain = repo.status(&[] as &[&str]).expect("status");

    let recovery =
        recover_stranded_worktree_swaps(temp.path(), &run_git(temp.path()), &porcelain, &|_| None)
            .expect("recovery");

    assert_eq!(
        recovery.kept[0].reason,
        KeptWorktreeSwapReason::OwnerUnknown
    );
    assert!(temp.path().join("note.md/.omo-reservation").exists());
}
