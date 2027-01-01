use std::path::{Path, PathBuf};
use std::sync::Arc;

use pretty_assertions::assert_eq;
use tempfile::TempDir;

use crate::git::exec::{GitExec, system_git_exec};
use crate::git::{GitMemoryRepo, GitMemoryRepoOptions, GitSeedFile, InitializeGitRepoOptions};

use crate::reflection::completion_protected::find_protected_notes;
use crate::reflection::completion_validation::{
    CompletionValidation, CompletionValidationOptions, validate_completion_with_options,
};
use crate::reflection::worktree::{ReflectionWorktree, create_reflection_worktree};

const NOTE: &str = "---\ndescription: Test note\n---\n\nbody\n";
const LOCKED: &str = "---\ndescription: Test note\nread_only: true\n---\n\nbody\n";

struct Fixture {
    _temp: TempDir,
    exec: Arc<dyn GitExec>,
    dir: PathBuf,
    base: String,
}

fn fixture(seeds: &[(&str, &str)]) -> Fixture {
    let temp = TempDir::new().expect("temp dir");
    let dir = temp.path().join("memory");
    let repo = GitMemoryRepo::new(GitMemoryRepoOptions {
        dir: dir.clone(),
        agent_id: "agent-protected".to_string(),
        exec: None,
        install_hooks: None,
    })
    .expect("open repo");
    repo.init(InitializeGitRepoOptions {
        seed_files: seeds
            .iter()
            .map(|(path, content)| GitSeedFile {
                relative_path: (*path).to_string(),
                content: (*content).to_string(),
            })
            .collect(),
        author_name: Some("Protected Agent".to_string()),
        install_hooks: None,
    })
    .expect("repo init");
    let base = repo.head().expect("head").expect("base commit");
    Fixture {
        _temp: temp,
        exec: system_git_exec(),
        dir,
        base,
    }
}

fn git(exec: &dyn GitExec, dir: &Path, args: &[&str]) -> String {
    let result = exec.run_in(dir, args).expect("git run");
    assert_eq!(result.code, 0, "git {}: {}", args.join(" "), result.stderr);
    result.stdout
}

fn commit_paths(exec: &dyn GitExec, dir: &Path, paths: &[&str], message: &str) -> String {
    let mut add: Vec<&str> = vec!["add", "-A", "--"];
    add.extend(paths);
    git(exec, dir, &add);
    git(
        exec,
        dir,
        &[
            "-c",
            "user.email=fixture@example.com",
            "-c",
            "user.name=fixture",
            "commit",
            "-qm",
            message,
        ],
    );
    git(exec, dir, &["rev-parse", "HEAD"]).trim().to_string()
}

fn write_at(dir: &Path, path: &str, content: &str) {
    let full = dir.join(path);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).expect("create parent");
    }
    std::fs::write(full, content).expect("write file");
}

#[test]
fn a_reflection_may_not_change_facts_read_only_notes_or_empty_an_existing_note() {
    let fixture = fixture(&[
        ("notes/facts/2026-12.md", NOTE),
        ("notes/locked.md", LOCKED),
        ("notes/topic.md", NOTE),
    ]);
    write_at(
        &fixture.dir,
        "notes/facts/2026-12.md",
        "---\ndescription: Test note\n---\n\nchanged\n",
    );
    write_at(
        &fixture.dir,
        "notes/locked.md",
        "---\ndescription: Test note\nread_only: true\n---\n\nchanged\n",
    );
    write_at(&fixture.dir, "notes/topic.md", "");
    let tip = commit_paths(
        fixture.exec.as_ref(),
        &fixture.dir,
        &[
            "notes/facts/2026-12.md",
            "notes/locked.md",
            "notes/topic.md",
        ],
        "change notes",
    );
    let found = find_protected_notes(
        fixture.exec.as_ref(),
        &fixture.dir,
        &fixture.base,
        &tip,
        false,
    )
    .expect("protected notes");
    assert_eq!(
        found.get("notes/facts/2026-12.md").map(String::as_str),
        Some("only the facts writer and dreams change notes/facts/")
    );
    assert_eq!(
        found.get("notes/locked.md").map(String::as_str),
        Some("the note is marked read_only: true")
    );
    assert_eq!(
        found.get("notes/topic.md").map(String::as_str),
        Some("the change would leave the note empty; a note is deleted, not emptied")
    );
    let dream = find_protected_notes(
        fixture.exec.as_ref(),
        &fixture.dir,
        &fixture.base,
        &tip,
        true,
    )
    .expect("protected notes");
    assert!(!dream.contains_key("notes/facts/2026-12.md"));
    assert!(dream.contains_key("notes/locked.md"));
}

#[test]
fn a_reflection_may_not_change_boundaries_or_agreements_even_with_case_variants() {
    let fixture = fixture(&[
        ("system/boundaries.md", NOTE),
        ("system/agreements.md", NOTE),
        ("notes/Locked.MD", LOCKED),
    ]);
    write_at(
        &fixture.dir,
        "system/boundaries.md",
        "---\ndescription: Test note\n---\n\nchanged\n",
    );
    write_at(
        &fixture.dir,
        "system/agreements.md",
        "---\ndescription: Test note\n---\n\nchanged\n",
    );
    write_at(
        &fixture.dir,
        "notes/Locked.MD",
        "---\ndescription: Test note\nread_only: true\n---\n\nchanged\n",
    );
    let tip = commit_paths(
        fixture.exec.as_ref(),
        &fixture.dir,
        &[
            "system/boundaries.md",
            "system/agreements.md",
            "notes/Locked.MD",
        ],
        "change protected",
    );
    let found = find_protected_notes(
        fixture.exec.as_ref(),
        &fixture.dir,
        &fixture.base,
        &tip,
        false,
    )
    .expect("protected notes");
    assert_eq!(
        found.get("system/boundaries.md").map(String::as_str),
        Some("system/boundaries.md may not be changed, deleted, or moved")
    );
    assert_eq!(
        found.get("system/agreements.md").map(String::as_str),
        Some("system/agreements.md may not be changed, deleted, or moved")
    );
    assert_eq!(
        found.get("notes/Locked.MD").map(String::as_str),
        Some("the note is marked read_only: true")
    );
}

#[test]
fn a_new_note_and_a_normal_edit_are_not_protected() {
    let fixture = fixture(&[("notes/topic.md", NOTE)]);
    write_at(
        &fixture.dir,
        "notes/topic.md",
        "---\ndescription: Test note\n---\n\nedited body\n",
    );
    write_at(&fixture.dir, "notes/new.md", NOTE);
    let tip = commit_paths(
        fixture.exec.as_ref(),
        &fixture.dir,
        &["notes/topic.md", "notes/new.md"],
        "edit and add",
    );
    let found = find_protected_notes(
        fixture.exec.as_ref(),
        &fixture.dir,
        &fixture.base,
        &tip,
        false,
    )
    .expect("protected notes");
    assert!(found.is_empty(), "{found:?}");
}

struct WorktreeFixture {
    _temp: TempDir,
    _repo: GitMemoryRepo,
    worktree: ReflectionWorktree,
    exec: Arc<dyn GitExec>,
}

fn worktree_fixture(seeds: &[(&str, &str)], run_id: &str) -> WorktreeFixture {
    let temp = TempDir::new().expect("temp dir");
    let repo = GitMemoryRepo::new(GitMemoryRepoOptions {
        dir: temp.path().join("memory"),
        agent_id: "agent-protected".to_string(),
        exec: None,
        install_hooks: None,
    })
    .expect("open repo");
    repo.init(InitializeGitRepoOptions {
        seed_files: seeds
            .iter()
            .map(|(path, content)| GitSeedFile {
                relative_path: (*path).to_string(),
                content: (*content).to_string(),
            })
            .collect(),
        author_name: Some("Protected Agent".to_string()),
        install_hooks: None,
    })
    .expect("repo init");
    let exec = system_git_exec();
    let worktree = create_reflection_worktree(
        &repo,
        run_id,
        &temp.path().join("worktrees"),
        exec.as_ref(),
        None,
    )
    .expect("create worktree");
    WorktreeFixture {
        _temp: temp,
        _repo: repo,
        worktree,
        exec,
    }
}

fn validate_with(fixture: &WorktreeFixture, may_condense: bool) -> CompletionValidation {
    validate_completion_with_options(
        &fixture.worktree,
        &fixture.worktree.base_commit_sha,
        fixture.exec.as_ref(),
        &CompletionValidationOptions { may_condense },
    )
}

#[test]
fn the_completion_gate_drops_protected_note_changes_and_keeps_a_valid_edit() {
    let fixture = worktree_fixture(
        &[
            ("notes/facts/2026-12.md", NOTE),
            ("notes/locked.md", LOCKED),
            ("notes/topic.md", NOTE),
        ],
        "run-protected-gate",
    );
    write_at(
        &fixture.worktree.dir,
        "notes/facts/2026-12.md",
        "---\ndescription: Test note\n---\n\nchanged\n",
    );
    write_at(
        &fixture.worktree.dir,
        "notes/locked.md",
        "---\ndescription: Test note\nread_only: true\n---\n\nchanged\n",
    );
    write_at(
        &fixture.worktree.dir,
        "notes/topic.md",
        "---\ndescription: Test note\n---\n\nedited body\n",
    );
    commit_paths(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            "notes/facts/2026-12.md",
            "notes/locked.md",
            "notes/topic.md",
        ],
        "change protected notes",
    );

    let reflection = validate_with(&fixture, false);

    match &reflection {
        CompletionValidation::Valid {
            changed_paths,
            dropped,
            ..
        } => {
            assert_eq!(changed_paths, &vec!["notes/topic.md".to_string()]);
            let dropped_paths: Vec<&str> =
                dropped.iter().map(|entry| entry.path.as_str()).collect();
            assert_eq!(
                dropped_paths,
                vec!["notes/facts/2026-12.md", "notes/locked.md"]
            );
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.dir.join("notes/facts/2026-12.md")).unwrap(),
        NOTE
    );
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.dir.join("notes/locked.md")).unwrap(),
        LOCKED
    );
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.dir.join("notes/topic.md")).unwrap(),
        "---\ndescription: Test note\n---\n\nedited body\n"
    );
}

#[test]
fn a_dream_completion_gate_allows_a_facts_change_but_still_drops_a_read_only_note_change() {
    let fixture = worktree_fixture(
        &[
            ("notes/facts/2026-12.md", NOTE),
            ("notes/locked.md", LOCKED),
        ],
        "run-protected-dream",
    );
    write_at(
        &fixture.worktree.dir,
        "notes/facts/2026-12.md",
        "---\ndescription: Test note\n---\n\nchanged\n",
    );
    write_at(
        &fixture.worktree.dir,
        "notes/locked.md",
        "---\ndescription: Test note\nread_only: true\n---\n\nchanged\n",
    );
    commit_paths(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &["notes/facts/2026-12.md", "notes/locked.md"],
        "dream change",
    );

    let dream = validate_with(&fixture, true);

    match &dream {
        CompletionValidation::Valid {
            changed_paths,
            dropped,
            ..
        } => {
            assert_eq!(changed_paths, &vec!["notes/facts/2026-12.md".to_string()]);
            assert_eq!(dropped.len(), 1);
            assert_eq!(dropped[0].path, "notes/locked.md");
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.dir.join("notes/locked.md")).unwrap(),
        LOCKED
    );
}
