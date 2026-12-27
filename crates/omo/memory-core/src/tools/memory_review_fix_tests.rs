// Source: packages/memory-core/src/tools/memory.ts, observed-versions.ts and commit-write.ts.
#[cfg(unix)]
use std::fs;

use crate::tools::memory::{
    MemoryToolParams, MemoryWriter, run_memory_tool, run_memory_tool_as,
    run_memory_tool_with_observations,
};
use crate::tools::memory_apply_patch_test_support::{create_patch_fixture, test_author};
use crate::tools::memory_cas_tests::observe;
use crate::tools::observed_versions::git_subcommand;
use crate::tools::tool_errors::MemoryToolErrorKind;

const NOTE: &str = "---\ndescription: Seed\n---\noriginal";

fn rename(old_path: &str, new_path: &str) -> MemoryToolParams {
    MemoryToolParams {
        command: Some("rename".into()),
        reason: "move".into(),
        old_path: Some(old_path.into()),
        new_path: Some(new_path.into()),
        ..Default::default()
    }
}

#[test]
fn directory_rename_refuses_an_observed_file_changed_after_the_read() {
    let (_temp, repo) = create_patch_fixture(&[("bundle.md/one.md", NOTE)]);
    let one = repo.dir.join("bundle.md/one.md");
    let observations = observe(&[&one]);
    run_memory_tool(
        &repo,
        &test_author(),
        &MemoryToolParams {
            command: Some("str_replace".into()),
            reason: "concurrent update".into(),
            file_path: Some("bundle.md/one.md".into()),
            old_string: Some("original".into()),
            new_string: Some("changed".into()),
            ..Default::default()
        },
        None,
    )
    .expect("concurrent write");
    let head = repo.head().expect("head");

    let error = run_memory_tool_with_observations(
        &repo,
        &test_author(),
        &rename("bundle.md", "archive.md"),
        None,
        &observations,
    )
    .expect_err("stale directory rename");

    assert!(matches!(error.kind, MemoryToolErrorKind::StaleRead { .. }));
    assert_eq!(repo.head().expect("head"), head);
    assert!(one.exists());
    assert!(!repo.dir.join("archive.md").exists());
}

#[cfg(unix)]
#[test]
fn single_file_edit_refuses_an_observed_symlink_retargeted_to_identical_bytes() {
    use std::os::unix::fs::symlink;

    let (_temp, repo) = create_patch_fixture(&[("one.md", NOTE), ("two.md", NOTE)]);
    let alias = repo.dir.join("alias.md");
    symlink("one.md", &alias).expect("create alias");
    repo.commit_write(&["alias.md"], "create alias", &test_author())
        .expect("commit alias");
    let mut observations = observe(&[&alias]);
    observations.aliases.insert(
        alias.clone(),
        alias.canonicalize().expect("canonical alias"),
    );
    fs::remove_file(&alias).expect("remove alias");
    symlink("two.md", &alias).expect("retarget alias");
    repo.commit_write(&["alias.md"], "retarget alias", &test_author())
        .expect("commit retarget");
    let head = repo.head().expect("head");

    let error = run_memory_tool_with_observations(
        &repo,
        &test_author(),
        &MemoryToolParams {
            command: Some("update_description".into()),
            reason: "edit through alias".into(),
            file_path: Some("alias.md".into()),
            description: Some("Changed".into()),
            ..Default::default()
        },
        None,
        &observations,
    )
    .expect_err("retargeted alias");

    assert!(matches!(
        error.kind,
        MemoryToolErrorKind::StaleRead { actual: None, .. }
    ));
    assert_eq!(repo.head().expect("head"), head);
    assert_eq!(
        fs::read_to_string(repo.dir.join("two.md")).expect("two"),
        NOTE
    );
}

#[test]
fn create_and_rename_refuse_a_path_observed_before_a_concurrent_delete() {
    for command in ["create", "rename"] {
        let (_temp, repo) = create_patch_fixture(&[("gone.md", NOTE), ("source.md", NOTE)]);
        let gone = repo.dir.join("gone.md");
        let observations = observe(&[&gone]);
        run_memory_tool(
            &repo,
            &test_author(),
            &MemoryToolParams {
                command: Some("delete".into()),
                reason: "concurrent delete".into(),
                file_path: Some("gone.md".into()),
                ..Default::default()
            },
            None,
        )
        .expect("concurrent delete");
        let head = repo.head().expect("head");
        let params = if command == "create" {
            MemoryToolParams {
                command: Some("create".into()),
                reason: "recreate".into(),
                file_path: Some("gone.md".into()),
                description: Some("Recreated".into()),
                file_text: Some("new".into()),
                ..Default::default()
            }
        } else {
            rename("source.md", "gone.md")
        };

        let error =
            run_memory_tool_with_observations(&repo, &test_author(), &params, None, &observations)
                .expect_err("stale target");

        assert!(
            matches!(
                error.kind,
                MemoryToolErrorKind::StaleRead { actual: None, .. }
            ),
            "{command}"
        );
        assert_eq!(repo.head().expect("head"), head, "{command}");
        assert!(!gone.exists(), "{command}");
        assert_eq!(repo.status(&[] as &[&str]).expect("status").trim(), "");
    }
}

#[test]
fn human_command_duplicate_insert_still_commits() {
    let note = "---\ndescription: Seed\n---\nalpha\nbeta";
    let (_temp, repo) = create_patch_fixture(&[("note.md", note)]);
    let head = repo.head().expect("head");

    let result = run_memory_tool_as(
        &repo,
        &test_author(),
        &MemoryToolParams {
            command: Some("insert".into()),
            reason: "repeat".into(),
            file_path: Some("note.md".into()),
            insert_line: Some(1),
            insert_text: Some("beta".into()),
            ..Default::default()
        },
        None,
        MemoryWriter::HumanCommand,
    )
    .expect("human insert");

    assert!(result.commit.is_some());
    assert_ne!(repo.head().expect("head"), head);
}

#[test]
fn git_subcommand_skips_global_options_and_ignores_path_arguments() {
    let args = |parts: &[&str]| {
        parts
            .iter()
            .map(|part| (*part).to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        git_subcommand(&args(&[
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "commit",
            "-m",
            "x"
        ])),
        Some("commit")
    );
    assert_eq!(
        git_subcommand(&args(&["add", "-A", "--", "commit"])),
        Some("add")
    );
    assert_eq!(git_subcommand(&args(&["--", "commit"])), None);
}
