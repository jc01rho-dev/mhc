use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use pretty_assertions::assert_eq;

use tempfile::TempDir;

use crate::git::exec::{
    GitExec, GitExecBytesResult, GitExecOptions, GitExecResult, system_git_exec,
};
use crate::git::{
    GitCommitAuthor, GitMemoryRepo, GitMemoryRepoOptions, GitSeedFile, InitializeGitRepoOptions,
};

use crate::reflection::completion_repair::describe_dropped_entries;
use crate::reflection::completion_validation::{
    CompletionValidation, CompletionValidationOptions, DreamTokenBudgetValidation,
    validate_completion, validate_completion_with_options, validate_dream_token_budget,
};
use crate::reflection::machine::DreamOrigin;
use crate::reflection::worktree::{ReflectionWorktree, create_reflection_worktree};

const PEM: &str = "-----BEGIN RSA PRIVATE KEY-----\nMIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSk\n-----END RSA PRIVATE KEY-----\n";
const GOOD: &str = "---\ndescription: A good note\n---\n\nbody\n";
const LEGACY: &str =
    "---\ndescription: Run the chain by default: verify, merge\n---\n\nlegacy body\n";

#[test]
fn pressure_dream_budget_rejects_committed_token_count_at_target() {
    assert!(matches!(
        validate_dream_token_budget(DreamOrigin::Pressure, 100, 100),
        DreamTokenBudgetValidation::BudgetNotMet { .. }
    ));
    assert!(matches!(
        validate_dream_token_budget(DreamOrigin::Idle, 1, 100),
        DreamTokenBudgetValidation::Valid { .. }
    ));
}

struct Fixture {
    _temp: TempDir,
    _repo: GitMemoryRepo,
    worktree: ReflectionWorktree,
    exec: Arc<dyn GitExec>,
}

fn fixture(seeds: &[(&str, &str)], run_id: &str) -> Fixture {
    let temp = TempDir::new().expect("temp dir");
    let repo = GitMemoryRepo::new(GitMemoryRepoOptions {
        dir: temp.path().join("memory"),
        agent_id: "agent-one".to_string(),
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
        author_name: Some("Reflection Agent".to_string()),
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
    Fixture {
        _temp: temp,
        _repo: repo,
        worktree,
        exec,
    }
}

fn git_out(exec: &dyn GitExec, dir: &Path, args: &[&str]) -> String {
    let result = exec.run_in(dir, args).expect("git run");
    assert_eq!(result.code, 0, "git {}: {}", args.join(" "), result.stderr);
    result.stdout
}

fn write_files(dir: &Path, files: &[(&str, &str)]) {
    for (path, content) in files {
        let full = dir.join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(full, content).expect("write file");
    }
}

fn commit_files(exec: &dyn GitExec, dir: &Path, files: &[(&str, &str)], message: &str) {
    write_files(dir, files);
    git_out(exec, dir, &["add", "-A"]);
    git_out(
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
}

fn tree_paths(exec: &dyn GitExec, dir: &Path) -> Vec<String> {
    git_out(exec, dir, &["ls-tree", "-r", "--name-only", "HEAD"])
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// A note whose body carries `content`, with a description that passes on its own.
fn leak_note(content: &str) -> String {
    format!("---\ndescription: Leak\n---\n\n{content}")
}

fn validate(fixture: &Fixture) -> CompletionValidation {
    validate_completion(
        &fixture.worktree,
        &fixture.worktree.base_commit_sha,
        fixture.exec.as_ref(),
    )
}

#[test]
fn given_an_uncommitted_worktree_edit_when_validated_then_it_reports_dirty_uncommitted() {
    let fixture = fixture(&[], "run-dirty");
    std::fs::write(fixture.worktree.dir.join("dirty.txt"), "dirty content\n").expect("write dirty");

    assert!(matches!(
        validate(&fixture),
        CompletionValidation::DirtyUncommitted { .. }
    ));
}

#[test]
fn given_altered_git_administration_file_when_validated_then_validation_fails() {
    let fixture = fixture(&[], "run-tamper");
    let git_file = &fixture.worktree.git_file_path;
    let original = std::fs::read_to_string(git_file).expect("read git file");
    std::fs::write(git_file, format!("{original}# tampered\n")).expect("tamper git file");

    match validate(&fixture) {
        CompletionValidation::Failed { detail } => {
            assert!(detail.contains("administration"), "{detail}");
        }
        other => panic!("expected Failed completion, got {other:?}"),
    }
}

#[test]
fn given_clean_worktree_with_valid_commit_when_validated_then_validation_succeeds() {
    let fixture = fixture(&[], "run-valid");
    std::fs::write(fixture.worktree.dir.join("learned.md"), "learned facts\n").expect("write file");

    let child_repo = GitMemoryRepo::new(GitMemoryRepoOptions {
        dir: fixture.worktree.dir.clone(),
        agent_id: "agent-valid".to_string(),
        exec: None,
        install_hooks: None,
    })
    .expect("open repo");

    child_repo
        .commit_write(
            &["learned.md"],
            "reflect: learned facts",
            &GitCommitAuthor {
                agent_id: "agent-valid".to_string(),
                author_name: "Valid Agent".to_string(),
                author_email: None,
            },
        )
        .expect("commit write");

    match validate(&fixture) {
        CompletionValidation::Valid {
            tip_sha,
            changed_paths,
            dropped,
            ..
        } => {
            assert_eq!(changed_paths, vec!["learned.md"]);
            assert!(dropped.is_empty());
            assert!(!tip_sha.is_empty());
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
}

#[test]
fn given_a_commit_with_malformed_frontmatter_when_validated_then_the_entry_is_dropped() {
    let fixture = fixture(&[], "run-frontmatter");
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[(
            "system/notes.md",
            "---\ndescription: by default: verify\n---\nbody\n",
        )],
        "reflect: notes",
    );

    match validate(&fixture) {
        CompletionValidation::NoChanges {
            tip_sha, dropped, ..
        } => {
            assert_eq!(tip_sha, fixture.worktree.base_commit_sha);
            assert_eq!(dropped.len(), 1);
            assert_eq!(dropped[0].path, "system/notes.md");
            assert!(
                dropped[0].reason.contains("invalid frontmatter: "),
                "{}",
                dropped[0].reason
            );
            assert!(
                dropped[0].reason.contains("safe YAML plain scalar"),
                "{}",
                dropped[0].reason
            );
        }
        other => panic!("expected NoChanges completion, got {other:?}"),
    }
}

#[test]
fn given_a_body_only_edit_of_legacy_frontmatter_when_validated_then_it_passes() {
    let fixture = fixture(
        &[("system/legacy.md", "---\ndescription: true\n---\nfirst\n")],
        "run-legacy",
    );
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[("system/legacy.md", "---\ndescription: true\n---\nsecond\n")],
        "reflect: body only",
    );

    match validate(&fixture) {
        CompletionValidation::Valid { changed_paths, .. } => {
            assert_eq!(changed_paths, vec!["system/legacy.md"])
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
}

#[test]
fn given_malformed_frontmatter_outside_the_content_set_when_validated_then_it_passes() {
    let fixture = fixture(&[], "run-scratch");
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[(
            "notes/scratch.md",
            "---\ndescription: by default: verify\n---\nbody\n",
        )],
        "reflect: scratch",
    );

    match validate(&fixture) {
        CompletionValidation::Valid { changed_paths, .. } => {
            assert_eq!(changed_paths, vec!["notes/scratch.md"])
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
}

#[test]
fn given_a_good_note_and_a_note_with_a_pem_block_when_validated_then_the_good_note_is_kept() {
    let fixture = fixture(&[], "run-partial");
    let leak = leak_note(PEM);
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            ("reference/good.md", GOOD),
            ("reference/leak.md", leak.as_str()),
        ],
        "two notes",
    );

    match validate(&fixture) {
        CompletionValidation::Valid {
            changed_paths,
            dropped,
            ..
        } => {
            assert_eq!(changed_paths, vec!["reference/good.md"]);
            let paths: Vec<&str> = dropped.iter().map(|entry| entry.path.as_str()).collect();
            assert_eq!(paths, vec!["reference/leak.md"]);
            assert!(
                !describe_dropped_entries(&dropped)
                    .contains("MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSk"),
                "{dropped:?}"
            );
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
    let tree = tree_paths(fixture.exec.as_ref(), &fixture.worktree.dir);
    assert!(!tree.contains(&"reference/leak.md".to_string()), "{tree:?}");
    assert_eq!(
        git_out(
            fixture.exec.as_ref(),
            &fixture.worktree.dir,
            &["status", "--porcelain"]
        ),
        ""
    );
}

#[test]
fn given_a_secret_only_in_an_earlier_commit_when_validated_then_the_history_carries_no_secret() {
    let fixture = fixture(&[], "run-transient");
    let secret = format!("---\ndescription: T\n---\n\n{PEM}");
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            ("reference/good.md", GOOD),
            ("reference/tmp.md", secret.as_str()),
        ],
        "add",
    );
    git_out(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &["rm", "-q", "reference/tmp.md"],
    );
    git_out(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            "-c",
            "user.email=fixture@example.com",
            "-c",
            "user.name=fixture",
            "commit",
            "-qm",
            "remove",
        ],
    );

    match validate(&fixture) {
        CompletionValidation::Valid { changed_paths, .. } => {
            assert_eq!(changed_paths, vec!["reference/good.md"]);
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
    let range = format!("{}..HEAD", fixture.worktree.base_commit_sha);
    assert_eq!(
        git_out(
            fixture.exec.as_ref(),
            &fixture.worktree.dir,
            &["rev-list", "--count", &range]
        )
        .trim(),
        "1"
    );
}

#[test]
fn given_a_note_whose_description_is_over_1024_characters_when_validated_then_it_is_dropped() {
    let fixture = fixture(&[], "run-long");
    let long = format!("---\ndescription: {}\n---\n\nbody\n", "x".repeat(1100));
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            ("reference/good.md", GOOD),
            ("reference/long.md", long.as_str()),
        ],
        "notes",
    );

    match validate(&fixture) {
        CompletionValidation::Valid {
            changed_paths,
            dropped,
            ..
        } => {
            assert_eq!(changed_paths, vec!["reference/good.md"]);
            assert_eq!(dropped[0].path, "reference/long.md");
            assert!(
                dropped[0].reason.contains("exceeds 1024 characters"),
                "{}",
                dropped[0].reason
            );
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
}

#[test]
fn given_a_frontmatter_less_root_file_moved_into_reference_when_validated_then_the_move_is_undone()
{
    let fixture = fixture(
        &[("notes-dump.md", "# Title\n\nno frontmatter\n")],
        "run-move",
    );
    std::fs::create_dir_all(fixture.worktree.dir.join("reference")).expect("reference dir");
    git_out(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &["mv", "notes-dump.md", "reference/notes-dump.md"],
    );
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[("reference/good.md", GOOD)],
        "move and add",
    );

    match validate(&fixture) {
        CompletionValidation::Valid { changed_paths, .. } => {
            assert_eq!(changed_paths, vec!["reference/good.md"]);
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
    let tree = tree_paths(fixture.exec.as_ref(), &fixture.worktree.dir);
    assert!(tree.contains(&"notes-dump.md".to_string()), "{tree:?}");
    assert!(
        !tree.contains(&"reference/notes-dump.md".to_string()),
        "{tree:?}"
    );
}

#[test]
fn given_a_repaired_tip_when_validated_again_then_the_dropped_entries_are_still_reported() {
    let fixture = fixture(&[], "run-repaired");
    let leak = leak_note(PEM);
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            ("reference/good.md", GOOD),
            ("reference/leak.md", leak.as_str()),
            (
                "reference/token=abc123456.md",
                "---\ndescription: Named\n---\n\nclean\n",
            ),
        ],
        "notes with password=hunter2Abrx9 in the subject",
    );

    let first = validate(&fixture);
    let second = validate(&fixture);

    let (first_tip, first_dropped) = match &first {
        CompletionValidation::Valid {
            tip_sha, dropped, ..
        } => (tip_sha.clone(), dropped.clone()),
        other => panic!("expected Valid completion, got {other:?}"),
    };
    assert_eq!(first_dropped.len(), 2);
    match &second {
        CompletionValidation::Valid {
            tip_sha, dropped, ..
        } => {
            assert_eq!(tip_sha, &first_tip);
            let mut paths: Vec<&str> = dropped.iter().map(|entry| entry.path.as_str()).collect();
            paths.sort_unstable();
            assert_eq!(paths, vec!["reference/***", "reference/leak.md"]);
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
    let message = git_out(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &["log", "-1", "--format=%B"],
    );
    assert!(
        message.contains("Omo-Completion-Dropped: {\"path\":\"reference/leak.md\",\"reason\":\"secret_like_content"),
        "{message}"
    );
    assert!(!message.contains("hunter2Abrx9"), "{message}");
    assert!(!message.contains("abc123456"), "{message}");
    assert!(
        !message.contains("MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSk"),
        "{message}"
    );
}

#[cfg(unix)]
#[test]
fn given_a_dropped_note_with_a_glob_pathspec_name_when_validated_then_only_that_note_is_dropped() {
    for name in [
        "reference/k*.md",
        "reference/k?ep1.md",
        "reference/k[e]ep1.md",
        ":!reference.md",
    ] {
        let fixture = fixture(
            &[("reference/keep1.md", GOOD), ("reference/keep2.md", GOOD)],
            "run-glob",
        );
        let leak = format!("---\ndescription: Leak\n---\n\n{PEM}");
        commit_files(
            fixture.exec.as_ref(),
            &fixture.worktree.dir,
            &[(name, leak.as_str()), ("reference/good.md", GOOD)],
            "glob name",
        );

        match validate(&fixture) {
            CompletionValidation::Valid {
                changed_paths,
                dropped,
                ..
            } => {
                assert_eq!(changed_paths, vec!["reference/good.md"], "{name}");
                let paths: Vec<&str> = dropped.iter().map(|entry| entry.path.as_str()).collect();
                assert_eq!(paths, vec![name]);
            }
            other => panic!("expected Valid completion for {name}, got {other:?}"),
        }
        let mut tree = tree_paths(fixture.exec.as_ref(), &fixture.worktree.dir);
        tree.sort_unstable();
        assert_eq!(
            tree,
            vec![
                "reference/good.md".to_string(),
                "reference/keep1.md".to_string(),
                "reference/keep2.md".to_string()
            ],
            "{name}"
        );
        assert_eq!(
            git_out(
                fixture.exec.as_ref(),
                &fixture.worktree.dir,
                &["status", "--porcelain"]
            ),
            "",
            "{name}"
        );
    }
}

#[cfg(unix)]
#[test]
fn given_an_existing_glob_named_note_that_gets_a_secret_when_validated_then_the_other_edit_is_kept()
{
    let globbed = "reference/k?ep*.md";
    let fixture = fixture(
        &[(globbed, GOOD), ("reference/keep1.md", GOOD)],
        "run-glob-edit",
    );
    let edited = GOOD.replace("body", "edited body");
    let leak = format!("---\ndescription: Leak\n---\n\n{PEM}");
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            (globbed, leak.as_str()),
            ("reference/keep1.md", edited.as_str()),
        ],
        "edit both",
    );

    match validate(&fixture) {
        CompletionValidation::Valid { changed_paths, .. } => {
            assert_eq!(changed_paths, vec!["reference/keep1.md"]);
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
    assert_eq!(
        git_out(
            fixture.exec.as_ref(),
            &fixture.worktree.dir,
            &["show", "HEAD:reference/keep1.md"]
        )
        .trim_end(),
        edited.trim_end()
    );
}

#[test]
fn given_a_valid_glob_named_note_when_the_agent_deletes_it_then_the_deletion_is_kept() {
    let fixture = fixture(
        &[("reference/k[e]p.md", GOOD), ("reference/keep1.md", GOOD)],
        "run-glob-delete",
    );
    git_out(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            "--literal-pathspecs",
            "rm",
            "-q",
            "--",
            "reference/k[e]p.md",
        ],
    );
    git_out(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            "-c",
            "user.email=fixture@example.com",
            "-c",
            "user.name=fixture",
            "commit",
            "-qm",
            "delete it",
        ],
    );

    match validate(&fixture) {
        CompletionValidation::Valid {
            changed_paths,
            dropped,
            ..
        } => {
            assert_eq!(changed_paths, vec!["reference/k[e]p.md"]);
            assert!(dropped.is_empty(), "{dropped:?}");
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
    assert_eq!(
        tree_paths(fixture.exec.as_ref(), &fixture.worktree.dir),
        vec!["reference/keep1.md".to_string()]
    );
}

#[test]
fn given_a_new_glob_named_note_without_frontmatter_when_validated_then_it_is_dropped() {
    let fixture = fixture(&[], "run-glob-bare");
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            ("reference/k[x].md", "no frontmatter here\n"),
            ("reference/good.md", GOOD),
        ],
        "bare glob note",
    );

    match validate(&fixture) {
        CompletionValidation::Valid {
            changed_paths,
            dropped,
            ..
        } => {
            assert_eq!(changed_paths, vec!["reference/good.md"]);
            let paths: Vec<&str> = dropped.iter().map(|entry| entry.path.as_str()).collect();
            assert_eq!(paths, vec!["reference/k[x].md"]);
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
}

/// The drop runs through pathspecs the agent chose, so every repair call must pin the literal-pathspec
/// environment; a user's own glob/icase setting must not turn one name into many.
type RecordedGitCalls = Vec<(Vec<String>, BTreeMap<String, String>)>;
struct EnvRecordingExec {
    inner: Arc<dyn GitExec>,
    calls: Mutex<RecordedGitCalls>,
}

impl GitExec for EnvRecordingExec {
    fn run(&self, argv: &[String], options: &GitExecOptions) -> std::io::Result<GitExecResult> {
        self.calls
            .lock()
            .expect("record calls")
            .push((argv.to_vec(), options.env.clone()));
        self.inner.run(argv, options)
    }

    fn run_bytes(
        &self,
        argv: &[String],
        options: &GitExecOptions,
    ) -> std::io::Result<GitExecBytesResult> {
        self.inner.run_bytes(argv, options)
    }
}

#[test]
fn given_a_dropped_note_when_the_branch_is_rewritten_then_every_pathspec_call_is_literal() {
    let fixture = fixture(&[], "run-env");
    let leak = leak_note(PEM);
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            ("reference/leak.md", leak.as_str()),
            ("reference/good.md", GOOD),
        ],
        "icase env",
    );
    let recording = EnvRecordingExec {
        inner: Arc::clone(&fixture.exec),
        calls: Mutex::new(Vec::new()),
    };

    let validation = validate_completion(
        &fixture.worktree,
        &fixture.worktree.base_commit_sha,
        &recording,
    );

    match validation {
        CompletionValidation::Valid { changed_paths, .. } => {
            assert_eq!(changed_paths, vec!["reference/good.md"]);
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
    let calls = recording.calls.lock().expect("calls");
    let repair_calls: Vec<&(Vec<String>, BTreeMap<String, String>)> = calls
        .iter()
        .filter(|(argv, _)| {
            argv.iter()
                .any(|arg| matches!(arg.as_str(), "reset" | "checkout" | "rm"))
        })
        .collect();
    assert!(
        !repair_calls.is_empty(),
        "the branch must have been rewritten"
    );
    for (argv, env) in repair_calls {
        assert_eq!(
            env.get("GIT_LITERAL_PATHSPECS").map(String::as_str),
            Some("1"),
            "{argv:?}"
        );
        assert_eq!(
            env.get("GIT_GLOB_PATHSPECS").map(String::as_str),
            Some("0"),
            "{argv:?}"
        );
        assert_eq!(
            env.get("GIT_ICASE_PATHSPECS").map(String::as_str),
            Some("0"),
            "{argv:?}"
        );
        assert_eq!(
            env.get("GIT_NOGLOB_PATHSPECS").map(String::as_str),
            Some("0"),
            "{argv:?}"
        );
    }
}

#[test]
fn given_a_secret_shaped_file_name_when_the_drop_is_described_then_the_note_never_prints_it() {
    let fixture = fixture(&[], "run-secret-name");
    let name = "reference/ghp_Ab3dEf5hJ7kL9mN1pQ3rS5tU7vW9xY1zB3C5.md";
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            (name, "---\ndescription: Named\n---\n\nclean\n"),
            ("reference/good.md", GOOD),
        ],
        "secret name",
    );

    match validate(&fixture) {
        CompletionValidation::Valid { dropped, .. } => {
            let note = describe_dropped_entries(&dropped);
            assert!(note.contains("Dropped 1 invalid memory entry"), "{note}");
            assert!(
                !note.contains("Ab3dEf5hJ7kL9mN1pQ3rS5tU7vW9xY1zB3C5"),
                "{note}"
            );
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
}

#[cfg(unix)]
#[test]
fn given_a_dropped_path_containing_a_pipe_when_validated_again_then_the_trailer_reads_it_back() {
    let fixture = fixture(&[], "run-pipe");
    let leak = leak_note(PEM);
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            ("reference/a | b.md", leak.as_str()),
            ("reference/good.md", GOOD),
        ],
        "pipe name",
    );

    let _ = validate(&fixture);
    match validate(&fixture) {
        CompletionValidation::Valid { dropped, .. } => {
            let paths: Vec<&str> = dropped.iter().map(|entry| entry.path.as_str()).collect();
            assert_eq!(paths, vec!["reference/a | b.md"]);
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
}

#[test]
fn given_every_changed_note_is_invalid_when_validated_then_the_run_reports_no_changes() {
    let fixture = fixture(&[], "run-all-invalid");
    let leak = leak_note(PEM);
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[("reference/leak.md", leak.as_str())],
        "leak",
    );

    match validate(&fixture) {
        CompletionValidation::NoChanges {
            tip_sha, dropped, ..
        } => {
            assert_eq!(tip_sha, fixture.worktree.base_commit_sha);
            let paths: Vec<&str> = dropped.iter().map(|entry| entry.path.as_str()).collect();
            assert_eq!(paths, vec!["reference/leak.md"]);
        }
        other => panic!("expected NoChanges completion, got {other:?}"),
    }
}

#[test]
fn given_a_skill_with_an_unquoted_colon_description_when_validated_then_the_entry_is_dropped() {
    let fixture = fixture(&[], "run-skill");
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[(
            "skills/deploy/SKILL.md",
            "---\nname: deploy\ndescription: Use by default: verify\n---\n\nsteps\n",
        )],
        "reflect skill",
    );

    match validate(&fixture) {
        CompletionValidation::NoChanges { dropped, .. } => {
            assert_eq!(dropped.len(), 1);
            assert_eq!(dropped[0].path, "skills/deploy/SKILL.md");
            assert!(
                dropped[0].reason.contains("not a safe YAML plain scalar"),
                "{}",
                dropped[0].reason
            );
        }
        other => panic!("expected NoChanges completion, got {other:?}"),
    }
}

#[test]
fn given_a_reference_note_without_a_description_when_validated_then_the_entry_is_dropped() {
    let fixture = fixture(&[], "run-no-description");
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[("reference/note.md", "---\nkind: note\n---\n\nbody\n")],
        "reflect note",
    );

    match validate(&fixture) {
        CompletionValidation::NoChanges { dropped, .. } => {
            let paths: Vec<&str> = dropped.iter().map(|entry| entry.path.as_str()).collect();
            assert_eq!(paths, vec!["reference/note.md"]);
        }
        other => panic!("expected NoChanges completion, got {other:?}"),
    }
}

#[test]
fn given_a_legacy_file_whose_body_is_edited_when_validated_then_it_stays_valid() {
    let fixture = fixture(&[("reference/legacy.md", LEGACY)], "run-legacy-body");
    let edited = LEGACY.replace("legacy body", "edited body");
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[("reference/legacy.md", edited.as_str())],
        "reflect legacy",
    );

    assert!(matches!(
        validate(&fixture),
        CompletionValidation::Valid { .. }
    ));
}

#[test]
fn given_a_legacy_file_whose_invalid_frontmatter_is_retouched_when_validated_then_it_is_dropped() {
    let fixture = fixture(&[("reference/legacy.md", LEGACY)], "run-legacy-retouch");
    let retouched = LEGACY.replace("verify, merge", "verify, test, merge");
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[("reference/legacy.md", retouched.as_str())],
        "reflect legacy header",
    );

    match validate(&fixture) {
        CompletionValidation::NoChanges { dropped, .. } => {
            let paths: Vec<&str> = dropped.iter().map(|entry| entry.path.as_str()).collect();
            assert_eq!(paths, vec!["reference/legacy.md"]);
        }
        other => panic!("expected NoChanges completion, got {other:?}"),
    }
}

#[test]
fn given_strict_frontmatter_and_a_deletion_when_validated_then_it_is_valid() {
    let fixture = fixture(&[("reference/old.md", LEGACY)], "run-strict-delete");
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[(
            "skills/deploy/SKILL.md",
            "---\nname: deploy\ndescription: \"Use by default: verify\"\nversion: 0.1.0\n---\n\nsteps\n",
        )],
        "reflect skill",
    );
    std::fs::remove_file(fixture.worktree.dir.join("reference/old.md")).expect("remove old");
    let child_repo = GitMemoryRepo::new(GitMemoryRepoOptions {
        dir: fixture.worktree.dir.clone(),
        agent_id: "agent-one".to_string(),
        exec: None,
        install_hooks: None,
    })
    .expect("open child repo");
    child_repo
        .commit_write(
            &["reference/old.md"],
            "forget",
            &GitCommitAuthor {
                agent_id: "agent-one".to_string(),
                author_name: "Reflection Agent".to_string(),
                author_email: None,
            },
        )
        .expect("commit write");

    match validate(&fixture) {
        CompletionValidation::Valid { changed_paths, .. } => {
            let mut sorted = changed_paths;
            sorted.sort_unstable();
            assert_eq!(sorted, vec!["reference/old.md", "skills/deploy/SKILL.md"]);
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
}

#[test]
fn given_a_tip_equal_to_the_base_when_validated_then_it_reports_no_changes() {
    let fixture = fixture(&[], "run-noop");

    match validate(&fixture) {
        CompletionValidation::NoChanges {
            tip_sha,
            changed_paths,
            dropped,
        } => {
            assert_eq!(tip_sha, fixture.worktree.base_commit_sha);
            assert!(changed_paths.is_empty());
            assert!(dropped.is_empty());
        }
        other => panic!("expected NoChanges completion, got {other:?}"),
    }
}

// A reflection may not edit `notes/facts/` (#16207), so the shrink tests use a ledger a reflection
// is allowed to change; otherwise the protected-note rule would drop it before the shrink check.
const SHRINK_LEDGER: &str = "reference/journal/2026-12.md";
const SHRINK_OTHER: &str = "notes/topic.md";

/// One cleanup case: its name, the ledger lines before the run, and the notes it wrote.
#[allow(clippy::type_complexity)]
type ShrinkCleanupCase = (&'static str, Vec<String>, Vec<(&'static str, Vec<String>)>);

fn shrink_facts(from: usize, to: usize) -> Vec<String> {
    (from..to)
        .map(|index| format!("- [2026-12-24] fact number {index}"))
        .collect()
}

fn shrink_note(lines: &[String]) -> String {
    format!("---\ndescription: Test note\n---\n{}\n", lines.join("\n"))
}

fn validate_shrink(fixture: &Fixture, may_condense: bool) -> CompletionValidation {
    validate_completion_with_options(
        &fixture.worktree,
        &fixture.worktree.base_commit_sha,
        fixture.exec.as_ref(),
        &CompletionValidationOptions { may_condense },
    )
}

#[test]
fn given_a_long_ledger_replaced_by_a_few_lines_when_validated_then_it_is_restored_and_the_other_note_kept()
 {
    let ledger = shrink_note(&shrink_facts(0, 300));
    let fixture = fixture(&[(SHRINK_LEDGER, ledger.as_str())], "run-shrink-few");
    let replacement = shrink_note(&[
        "# December".to_string(),
        String::new(),
        "- [2026-12-24] fact number 900".to_string(),
    ]);
    let other = shrink_note(&["learned".to_string()]);
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            (SHRINK_LEDGER, replacement.as_str()),
            (SHRINK_OTHER, other.as_str()),
        ],
        "reflect",
    );

    let validation = validate(&fixture);

    match &validation {
        CompletionValidation::Valid {
            changed_paths,
            dropped,
            ..
        } => {
            assert_eq!(changed_paths, &vec![SHRINK_OTHER.to_string()]);
            assert_eq!(dropped.len(), 1);
            assert_eq!(dropped[0].path, SHRINK_LEDGER);
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.dir.join(SHRINK_LEDGER)).expect("ledger"),
        ledger
    );
}

#[test]
fn given_a_ledger_with_a_heading_above_every_fact_when_only_one_line_is_left_then_it_is_restored() {
    let ledger = shrink_note(
        &shrink_facts(0, 300)
            .into_iter()
            .flat_map(|fact| ["## Record".to_string(), fact])
            .collect::<Vec<_>>(),
    );
    let fixture = fixture(&[(SHRINK_LEDGER, ledger.as_str())], "run-shrink-heading");
    let replacement = shrink_note(&["## Record".to_string(), "one".to_string()]);
    let other = shrink_note(&["learned".to_string()]);
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            (SHRINK_LEDGER, replacement.as_str()),
            (SHRINK_OTHER, other.as_str()),
        ],
        "reflect",
    );

    let validation = validate(&fixture);

    match &validation {
        CompletionValidation::Valid {
            changed_paths,
            dropped,
            ..
        } => {
            assert_eq!(changed_paths, &vec![SHRINK_OTHER.to_string()]);
            assert_eq!(dropped.len(), 1);
            assert_eq!(dropped[0].path, SHRINK_LEDGER);
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.dir.join(SHRINK_LEDGER)).expect("ledger"),
        ledger
    );
}

#[test]
fn given_notes_whose_lost_lines_survive_only_in_another_shrunk_note_when_validated_then_all_are_restored()
 {
    let own = [
        shrink_facts(0, 200),
        shrink_facts(1000, 1300),
        shrink_facts(2000, 2700),
        shrink_facts(3000, 4000),
    ];
    let path = |index: usize| format!("reference/n{index}.md");
    let ledger = shrink_note(&["- one".to_string()]);
    let originals: Vec<String> = own
        .iter()
        .map(|lines| shrink_note(lines.as_slice()))
        .collect();
    let paths: Vec<String> = (0..4).map(path).collect();
    let mut seeds: Vec<(&str, &str)> = vec![(SHRINK_LEDGER, ledger.as_str())];
    for (index, original) in originals.iter().enumerate() {
        seeds.push((paths[index].as_str(), original.as_str()));
    }
    let fixture = fixture(&seeds, "run-shrink-survive");
    let n1 = shrink_note(&own[0][..130]);
    let n2 = shrink_note(&own[1][..160]);
    let n3 = shrink_note(&own[2][..360]);
    let short = shrink_note(&["- short".to_string()]);
    let other = shrink_note(&["learned".to_string()]);
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            (paths[0].as_str(), short.as_str()),
            (paths[1].as_str(), n1.as_str()),
            (paths[2].as_str(), n2.as_str()),
            (paths[3].as_str(), n3.as_str()),
            (SHRINK_OTHER, other.as_str()),
        ],
        "reflect",
    );

    let validation = validate(&fixture);

    match &validation {
        CompletionValidation::Valid {
            changed_paths,
            dropped,
            ..
        } => {
            assert_eq!(changed_paths, &vec![SHRINK_OTHER.to_string()]);
            let mut dropped_paths: Vec<&str> =
                dropped.iter().map(|entry| entry.path.as_str()).collect();
            dropped_paths.sort_unstable();
            let mut expected: Vec<&str> = paths.iter().map(String::as_str).collect();
            expected.sort_unstable();
            assert_eq!(dropped_paths, expected);
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
}

#[test]
fn given_notes_that_each_hold_the_start_of_the_next_longer_one_when_cut_then_all_are_restored() {
    let sizes = [1200usize, 500, 200, 80];
    let path = |index: usize| format!("reference/n{index}.md");
    let ledger = shrink_note(&["- one".to_string()]);
    let originals: Vec<String> = sizes
        .iter()
        .map(|size| shrink_note(&shrink_facts(0, *size)))
        .collect();
    let paths: Vec<String> = (0..4).map(path).collect();
    let mut seeds: Vec<(&str, &str)> = vec![(SHRINK_LEDGER, ledger.as_str())];
    for (index, original) in originals.iter().enumerate() {
        seeds.push((paths[index].as_str(), original.as_str()));
    }
    let fixture = fixture(&seeds, "run-shrink-chain");
    let cuts: Vec<String> = (0..4)
        .map(|index| shrink_note(&shrink_facts(0, sizes.get(index + 1).copied().unwrap_or(1))))
        .collect();
    let other = shrink_note(&["learned".to_string()]);
    let mut files: Vec<(&str, &str)> = paths
        .iter()
        .enumerate()
        .map(|(index, path)| (path.as_str(), cuts[index].as_str()))
        .collect();
    files.push((SHRINK_OTHER, other.as_str()));
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &files,
        "reflect",
    );

    let validation = validate(&fixture);

    match &validation {
        CompletionValidation::Valid {
            changed_paths,
            dropped,
            ..
        } => {
            assert_eq!(changed_paths, &vec![SHRINK_OTHER.to_string()]);
            let mut dropped_paths: Vec<&str> =
                dropped.iter().map(|entry| entry.path.as_str()).collect();
            dropped_paths.sort_unstable();
            let mut expected: Vec<&str> = paths.iter().map(String::as_str).collect();
            expected.sort_unstable();
            assert_eq!(dropped_paths, expected);
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
}

#[test]
fn given_a_dream_run_when_it_condenses_a_long_ledger_then_the_change_is_kept() {
    let ledger = shrink_note(&shrink_facts(0, 300));
    let fixture = fixture(&[(SHRINK_LEDGER, ledger.as_str())], "run-shrink-dream");
    let summary = shrink_note(&["- 2026-12: summary".to_string()]);
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[(SHRINK_LEDGER, summary.as_str())],
        "reflect",
    );

    let validation = validate_shrink(&fixture, true);

    match validation {
        CompletionValidation::Valid {
            changed_paths,
            dropped,
            ..
        } => {
            assert_eq!(changed_paths, vec![SHRINK_LEDGER.to_string()]);
            assert!(dropped.is_empty());
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
}

#[test]
fn given_a_cleanup_that_keeps_most_lines_when_validated_then_it_is_kept() {
    let repeated_before: Vec<String> = (0..3).flat_map(|_| shrink_facts(0, 60)).collect();
    let reworded_after: Vec<String> = shrink_facts(0, 300)
        .into_iter()
        .enumerate()
        .map(|(index, fact)| {
            if index < 200 {
                format!("{fact} (confirmed)")
            } else {
                fact
            }
        })
        .collect();
    let cases: Vec<ShrinkCleanupCase> = vec![
        (
            "repeated lines are merged",
            repeated_before,
            vec![(SHRINK_LEDGER, shrink_facts(0, 60))],
        ),
        (
            "most lines move to another note",
            shrink_facts(0, 300),
            vec![
                (SHRINK_LEDGER, shrink_facts(0, 20)),
                (SHRINK_OTHER, shrink_facts(20, 300)),
            ],
        ),
        (
            "most lines are reworded",
            shrink_facts(0, 300),
            vec![(SHRINK_LEDGER, reworded_after)],
        ),
        (
            "a short note is rewritten",
            shrink_facts(0, 40),
            vec![(SHRINK_LEDGER, vec!["- merged".to_string()])],
        ),
    ];
    for (name, before, after) in cases {
        let original = shrink_note(&before);
        let fixture = fixture(&[(SHRINK_LEDGER, original.as_str())], "run-shrink-cleanup");
        let contents: Vec<(&str, String)> = after
            .iter()
            .map(|(path, lines)| (*path, shrink_note(lines)))
            .collect();
        let files: Vec<(&str, &str)> = contents
            .iter()
            .map(|(path, content)| (*path, content.as_str()))
            .collect();
        commit_files(
            fixture.exec.as_ref(),
            &fixture.worktree.dir,
            &files,
            "reflect",
        );

        let validation = validate(&fixture);

        match &validation {
            CompletionValidation::Valid { dropped, .. } => {
                assert!(dropped.is_empty(), "{name}: {validation:?}");
            }
            other => panic!("{name}: expected Valid completion, got {other:?}"),
        }
        for (path, content) in &contents {
            assert_eq!(
                &std::fs::read_to_string(fixture.worktree.dir.join(path)).expect("file"),
                content,
                "{name}: {path}"
            );
        }
    }
}

struct UnreadableLedgerExec {
    inner: Arc<dyn GitExec>,
    spec: String,
}

impl GitExec for UnreadableLedgerExec {
    fn run(&self, argv: &[String], options: &GitExecOptions) -> std::io::Result<GitExecResult> {
        if argv.iter().any(|arg| arg == &self.spec) {
            return Ok(GitExecResult {
                code: 128,
                stdout: String::new(),
                stderr: "fatal: unable to read blob".to_string(),
                termination: None,
            });
        }
        self.inner.run(argv, options)
    }

    fn run_bytes(
        &self,
        argv: &[String],
        options: &GitExecOptions,
    ) -> std::io::Result<GitExecBytesResult> {
        self.inner.run_bytes(argv, options)
    }
}

#[test]
fn given_git_cannot_read_the_old_ledger_when_the_run_rewrote_it_then_the_run_fails() {
    let ledger = shrink_note(&shrink_facts(0, 300));
    let fixture = fixture(&[(SHRINK_LEDGER, ledger.as_str())], "run-shrink-unreadable");
    let short = shrink_note(&["- short".to_string()]);
    commit_files(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[(SHRINK_LEDGER, short.as_str())],
        "reflect",
    );
    let unreadable = UnreadableLedgerExec {
        inner: Arc::clone(&fixture.exec),
        spec: format!("{}:{SHRINK_LEDGER}", fixture.worktree.base_commit_sha),
    };

    let validation = validate_completion(
        &fixture.worktree,
        &fixture.worktree.base_commit_sha,
        &unreadable,
    );

    match validation {
        CompletionValidation::Failed { detail } => {
            assert_eq!(detail, "fatal: unable to read blob");
        }
        other => panic!("expected Failed completion, got {other:?}"),
    }
}

const PROTECTED_FACTS: &str = "notes/facts/2026-12.md";
const PROTECTED_LOCKED: &str = "notes/locked.md";
const PROTECTED_TOPIC: &str = "notes/topic.md";
const PROTECTED_QUOTED: &str = "reference/quoted.md";

fn protected_note(body: &str, header: &str) -> String {
    format!("---\ndescription: Test note\n{header}---\n{body}\n")
}

fn commit_changes(
    exec: &dyn GitExec,
    dir: &Path,
    files: &[(&str, &str)],
    removed: &[&str],
    message: &str,
) {
    write_files(dir, files);
    for path in removed {
        std::fs::remove_file(dir.join(path)).expect("remove file");
    }
    git_out(exec, dir, &["add", "-A"]);
    git_out(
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
}

#[test]
fn given_a_reflection_that_touched_protected_notes_when_validated_then_they_are_restored_and_its_other_note_lands()
 {
    let seed_facts = protected_note("- fact", "");
    let seed_locked = protected_note("locked", "read_only: true\n");
    let seed_topic = protected_note("topic", "");
    let seed_quoted = protected_note("read_only: true", "");
    let fixture = fixture(
        &[
            (PROTECTED_FACTS, seed_facts.as_str()),
            (PROTECTED_LOCKED, seed_locked.as_str()),
            (PROTECTED_TOPIC, seed_topic.as_str()),
            (PROTECTED_QUOTED, seed_quoted.as_str()),
        ],
        "run-protected-reflection",
    );
    let changed_facts = protected_note("- fact\n- another", "");
    let new_facts = protected_note("- new", "");
    let changed_quoted = protected_note("edited", "");
    commit_changes(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            (PROTECTED_FACTS, changed_facts.as_str()),
            ("notes/facts/2027-01.md", new_facts.as_str()),
            (PROTECTED_TOPIC, ""),
            (PROTECTED_QUOTED, changed_quoted.as_str()),
        ],
        &[PROTECTED_LOCKED],
        "reflect",
    );

    let validation = validate(&fixture);

    match &validation {
        CompletionValidation::Valid {
            changed_paths,
            dropped,
            ..
        } => {
            assert_eq!(changed_paths, &vec![PROTECTED_QUOTED.to_string()]);
            let reasons: BTreeMap<&str, &str> = dropped
                .iter()
                .map(|entry| (entry.path.as_str(), entry.reason.as_str()))
                .collect();
            assert_eq!(reasons.len(), 4, "{reasons:?}");
            assert!(
                reasons[PROTECTED_FACTS].contains("facts writer"),
                "{reasons:?}"
            );
            assert!(
                reasons["notes/facts/2027-01.md"].contains("facts writer"),
                "{reasons:?}"
            );
            assert!(
                reasons[PROTECTED_LOCKED].contains("read_only"),
                "{reasons:?}"
            );
            assert!(reasons[PROTECTED_TOPIC].contains("empty"), "{reasons:?}");
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.dir.join(PROTECTED_FACTS)).expect("facts"),
        seed_facts
    );
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.dir.join(PROTECTED_LOCKED)).expect("locked"),
        seed_locked
    );
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.dir.join(PROTECTED_TOPIC)).expect("topic"),
        seed_topic
    );
    assert!(!fixture.worktree.dir.join("notes/facts/2027-01.md").exists());
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.dir.join(PROTECTED_QUOTED)).expect("quoted"),
        changed_quoted
    );
}

#[test]
fn given_a_dream_when_it_archives_facts_and_touches_a_read_only_note_then_only_the_read_only_note_is_restored()
 {
    let seed_facts = protected_note("- fact", "");
    let seed_locked = protected_note("locked", "read_only: true\n");
    let fixture = fixture(
        &[
            (PROTECTED_FACTS, seed_facts.as_str()),
            (PROTECTED_LOCKED, seed_locked.as_str()),
        ],
        "run-protected-dream",
    );
    let archive = "# Archive\n\n- 2026-12 (notes/facts/2026-12.md): one fact, kept in short.\n";
    let changed_locked = protected_note("changed", "read_only: true\n");
    commit_changes(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            ("ARCHIVE.md", archive),
            (PROTECTED_LOCKED, changed_locked.as_str()),
        ],
        &[PROTECTED_FACTS],
        "dream",
    );

    let validation = validate_shrink(&fixture, true);

    match &validation {
        CompletionValidation::Valid {
            changed_paths,
            dropped,
            ..
        } => {
            assert_eq!(
                changed_paths,
                &vec!["ARCHIVE.md".to_string(), PROTECTED_FACTS.to_string()]
            );
            assert_eq!(dropped.len(), 1, "{dropped:?}");
            assert_eq!(dropped[0].path, PROTECTED_LOCKED);
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.dir.join(PROTECTED_LOCKED)).expect("locked"),
        seed_locked
    );
}

#[test]
fn given_a_dream_that_moved_the_boundaries_and_changed_an_upper_case_locked_note_when_validated_then_both_are_restored()
 {
    const BOUNDARIES: &str = "system/boundaries.md";
    const UPPER_LOCKED: &str = "notes/LOCKED.MD";
    let seed_boundaries = protected_note("boundary", "");
    let seed_locked = protected_note("locked", "read_only: true\n");
    let fixture = fixture(
        &[
            (BOUNDARIES, seed_boundaries.as_str()),
            (UPPER_LOCKED, seed_locked.as_str()),
        ],
        "run-protected-boundaries",
    );
    let changed_locked = protected_note("changed", "read_only: true\n");
    commit_changes(
        fixture.exec.as_ref(),
        &fixture.worktree.dir,
        &[
            ("notes/moved.md", seed_boundaries.as_str()),
            (UPPER_LOCKED, changed_locked.as_str()),
        ],
        &[BOUNDARIES],
        "dream",
    );

    let validation = validate_shrink(&fixture, true);

    match &validation {
        CompletionValidation::Valid {
            changed_paths,
            dropped,
            ..
        } => {
            assert_eq!(changed_paths, &vec!["notes/moved.md".to_string()]);
            let reasons: BTreeMap<&str, &str> = dropped
                .iter()
                .map(|entry| (entry.path.as_str(), entry.reason.as_str()))
                .collect();
            assert_eq!(reasons.len(), 2, "{reasons:?}");
            assert!(
                reasons[BOUNDARIES].contains("may not be deleted or moved"),
                "{reasons:?}"
            );
            assert!(reasons[UPPER_LOCKED].contains("read_only"), "{reasons:?}");
        }
        other => panic!("expected Valid completion, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.dir.join(BOUNDARIES)).expect("boundaries"),
        seed_boundaries
    );
}
