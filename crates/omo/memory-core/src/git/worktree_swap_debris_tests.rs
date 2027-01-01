use std::fs;
use std::path::Path;
use std::process::Command;

use pretty_assertions::assert_eq;

use super::super::errors::GitError;
use super::super::exec::GitExecResult;
use super::super::repo::GitMemoryRepo;
use super::super::repo_types::{GitSeedFile, InitializeGitRepoOptions};
use super::{
    KeptWorktreeSwapArtifact, KeptWorktreeSwapReason, StrandedWorktreeSwapError,
    WorktreeSwapRecovery, recover_stranded_worktree_swaps, unquote_porcelain_path,
};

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

const OTHER_ID: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";

/// Settles what `git status` lists, as a host that found no other user of the repository.
fn settle(dir: &Path, repo: &GitMemoryRepo) -> WorktreeSwapRecovery {
    let porcelain = repo.status(&[] as &[&str]).expect("status");
    recover_stranded_worktree_swaps(dir, &run_git(dir), &porcelain, &|_| Some(Vec::new()))
        .expect("recovery")
}

fn reasons(recovery: &WorktreeSwapRecovery) -> Vec<KeptWorktreeSwapReason> {
    recovery.kept.iter().map(|kept| kept.reason).collect()
}

#[test]
fn copies_that_differ_and_are_not_in_git_are_all_kept() {
    let (temp, repo) = repo_with("note.md");
    let first = strand_moved(temp.path(), "note.md", DEAD_PID);
    let second = temp
        .path()
        .join(format!(".note.md.omo-moved-{DEAD_PID}-{OTHER_ID}"));
    fs::write(&first, "one\n").expect("first");
    fs::write(&second, "two\n").expect("second");

    let recovery = settle(temp.path(), &repo);

    assert_eq!(reasons(&recovery), [KeptWorktreeSwapReason::Ambiguous; 2]);
    assert!(first.exists() && second.exists());
    assert!(!temp.path().join("note.md").exists());
}

#[test]
fn the_copy_git_has_is_restored_and_the_other_one_is_kept() {
    let (temp, repo) = repo_with("note.md");
    let committed = strand_moved(temp.path(), "note.md", DEAD_PID);
    let other = temp
        .path()
        .join(format!(".note.md.omo-reserved-{DEAD_PID}-{OTHER_ID}"));
    fs::write(&other, "only copy\n").expect("other");

    let recovery = settle(temp.path(), &repo);

    assert_eq!(
        fs::read_to_string(temp.path().join("note.md")).expect("restored"),
        NOTE
    );
    assert!(!committed.exists());
    assert_eq!(
        reasons(&recovery),
        [KeptWorktreeSwapReason::ContentNotInGit]
    );
    assert_eq!(fs::read_to_string(other).expect("kept"), "only copy\n");
}

#[test]
fn a_copy_that_git_still_has_is_deleted_beside_a_newer_file() {
    let (temp, repo) = repo_with("note.md");
    let moved = strand_moved(temp.path(), "note.md", DEAD_PID);
    fs::write(temp.path().join("note.md"), "newer\n").expect("target");

    let recovery = settle(temp.path(), &repo);

    assert!(recovery.kept.is_empty(), "{recovery:?}");
    assert!(!moved.exists());
    assert_eq!(
        fs::read_to_string(temp.path().join("note.md")).expect("target"),
        "newer\n"
    );
}

#[test]
fn a_reservation_gives_way_to_the_moved_file_and_a_used_one_is_kept() {
    for extra in [false, true] {
        let (temp, repo) = repo_with("note.md");
        let moved = strand_moved(temp.path(), "note.md", DEAD_PID);
        let target = temp.path().join("note.md");
        let claim = temp
            .path()
            .join(format!(".note.md.omo-reserved-{DEAD_PID}-{OTHER_ID}"));
        for directory in [&target, &claim] {
            fs::create_dir(directory).expect("reservation");
            fs::write(directory.join(".omo-reservation"), ID).expect("marker");
            if extra {
                fs::write(directory.join("mine.md"), "mine\n").expect("extra");
            }
        }

        let recovery = settle(temp.path(), &repo);

        if extra {
            assert!(target.join("mine.md").exists() && claim.join("mine.md").exists());
            assert!(moved.exists());
            assert!(recovery.restored.is_empty() && recovery.removed.is_empty());
            assert!(reasons(&recovery).contains(&KeptWorktreeSwapReason::NotSwapDebris));
        } else {
            assert_eq!(fs::read_to_string(&target).expect("restored"), NOTE);
            assert!(!claim.exists() && !moved.exists());
            assert!(recovery.kept.is_empty(), "{recovery:?}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_symlink_under_a_swap_name_is_neither_followed_nor_deleted() {
    let outside = tempfile::tempdir().expect("outside");
    fs::write(outside.path().join("secret"), NOTE).expect("outside file");
    for link_target in ["secret", "missing"] {
        for kind in ["omo-moved", "omo-reserved", "omo"] {
            let (temp, repo) = repo_with("note.md");
            fs::remove_file(temp.path().join("note.md")).expect("remove");
            let link = temp.path().join(format!(".note.md.{kind}-{DEAD_PID}-{ID}"));
            std::os::unix::fs::symlink(outside.path().join(link_target), &link).expect("symlink");

            let recovery = settle(temp.path(), &repo);

            assert_eq!(
                reasons(&recovery),
                [KeptWorktreeSwapReason::NotSwapDebris],
                "{kind} to {link_target}"
            );
            assert!(fs::symlink_metadata(&link).expect("link").is_symlink());
            assert!(!temp.path().join("note.md").exists());
        }
    }
    assert!(outside.path().join("secret").exists());
}

#[test]
fn a_name_whose_target_is_no_memory_file_is_not_debris() {
    let parent = tempfile::tempdir().expect("parent");
    let dir = parent.path().join("repo");
    fs::create_dir(&dir).expect("repo");
    let unused = |_: &[String]| -> Result<GitExecResult, GitError> { panic!("no git call") };
    for target in [".", "..", ".git", ".GIT"] {
        for name in [
            format!(".{target}.omo-moved-{DEAD_PID}-{ID}"),
            format!(".{target}.omo-{DEAD_PID}-{ID}"),
            format!(".{target}.omo-reserved-{DEAD_PID}-{ID}/.omo-reservation"),
        ] {
            let recovery =
                recover_stranded_worktree_swaps(&dir, &unused, &format!("?? {name}\n"), &|_| {
                    Some(Vec::new())
                })
                .expect("recovery");
            assert_eq!(recovery, WorktreeSwapRecovery::default(), "{name}");
        }
    }
}

#[test]
fn only_debris_waiting_on_a_process_is_waiting() {
    let artifact = |reason: KeptWorktreeSwapReason| KeptWorktreeSwapArtifact {
        path: ".note.md.omo-moved-1-x".into(),
        reason,
        pids: Vec::new(),
    };
    assert!(
        StrandedWorktreeSwapError::from_kept(vec![artifact(KeptWorktreeSwapReason::OwnerAlive)])
            .waiting
    );
    assert!(
        StrandedWorktreeSwapError::from_kept(vec![artifact(KeptWorktreeSwapReason::RepoInUse)])
            .waiting
    );
    assert!(
        !StrandedWorktreeSwapError::from_kept(vec![artifact(
            KeptWorktreeSwapReason::ContentNotInGit
        )])
        .waiting
    );
    assert!(
        !StrandedWorktreeSwapError::from_kept(vec![
            artifact(KeptWorktreeSwapReason::OwnerAlive),
            artifact(KeptWorktreeSwapReason::ContentNotInGit),
        ])
        .waiting
    );
    assert!(!StrandedWorktreeSwapError::from_kept(Vec::new()).waiting);
}

#[test]
fn octal_escapes_decode_to_the_bytes_of_the_name() {
    assert_eq!(
        unquote_porcelain_path(r#""caf\303\251\t\"a\".md""#),
        "café\t\"a\".md"
    );
    assert_eq!(unquote_porcelain_path("plain.md"), "plain.md");
}
