#![cfg(unix)]
// Source: packages/memory-core/src/tools/observed-versions.ts and commit-write.ts.
use std::fs;

use crate::tools::memory::{MemoryToolParams, run_memory_tool, run_memory_tool_with_observations};
use crate::tools::memory_apply_patch_test_support::{create_patch_fixture, test_author};
use crate::tools::memory_cas_tests::observe;
use crate::tools::tool_errors::MemoryToolErrorKind;

const NOTE: &str = "---\ndescription: Seed\n---\noriginal";

fn delete(path: &str) -> MemoryToolParams {
    MemoryToolParams {
        command: Some("delete".into()),
        reason: "delete".into(),
        file_path: Some(path.into()),
        ..Default::default()
    }
}

#[cfg(unix)]
#[test]
fn directory_delete_accepts_an_unchanged_observed_symlink() {
    use std::os::unix::fs::symlink;

    let (_temp, repo) =
        create_patch_fixture(&[("reference/one.md", NOTE), ("reference/two.md", NOTE)]);
    let alias = repo.dir.join("reference/alias.md");
    symlink("one.md", &alias).expect("create alias");
    repo.commit_write(&["reference/alias.md"], "create alias", &test_author())
        .expect("commit alias");
    let mut observations = observe(&[&alias]);
    observations.aliases.insert(
        alias.clone(),
        alias.canonicalize().expect("canonical alias"),
    );

    let result = run_memory_tool_with_observations(
        &repo,
        &test_author(),
        &delete("reference"),
        None,
        &observations,
    )
    .expect("unchanged observed symlink");

    assert!(result.commit.is_some());
    assert!(!repo.dir.join("reference").exists());
}

#[cfg(unix)]
#[test]
fn directory_delete_refuses_an_observed_alias_outside_the_repository() {
    use std::os::unix::fs::symlink;

    let outside = tempfile::tempdir().expect("outside dir");
    let target = outside.path().join("note.md");
    fs::write(&target, NOTE).expect("outside note");
    let (_temp, repo) = create_patch_fixture(&[("reference/one.md", NOTE)]);
    let alias = repo.dir.join("reference/out.md");
    symlink(&target, &alias).expect("create outside alias");
    repo.commit_write(&["reference/out.md"], "outside alias", &test_author())
        .expect("commit alias");
    let mut observations = observe(&[&alias]);
    observations.aliases.insert(
        alias.clone(),
        target.canonicalize().expect("canonical target"),
    );
    let head = repo.head().expect("head");

    let error = run_memory_tool_with_observations(
        &repo,
        &test_author(),
        &delete("reference"),
        None,
        &observations,
    )
    .expect_err("outside alias");

    assert!(matches!(error.kind, MemoryToolErrorKind::StaleRead { .. }));
    assert_eq!(repo.head().expect("head"), head);
    assert!(repo.dir.join("reference/one.md").exists());
}

#[cfg(unix)]
#[test]
fn directory_delete_checks_an_outside_alias_that_points_into_the_directory() {
    use std::os::unix::fs::symlink;

    let (_temp, repo) = create_patch_fixture(&[("reference/one.md", NOTE), ("keep.md", NOTE)]);
    let alias = repo.dir.join("link.md");
    symlink("reference/one.md", &alias).expect("create alias");
    repo.commit_write(&["link.md"], "create alias", &test_author())
        .expect("commit alias");
    let mut observations = observe(&[&alias]);
    observations.aliases.insert(
        alias.clone(),
        alias.canonicalize().expect("canonical alias"),
    );
    run_memory_tool(
        &repo,
        &test_author(),
        &MemoryToolParams {
            command: Some("str_replace".into()),
            reason: "concurrent update".into(),
            file_path: Some("reference/one.md".into()),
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
        &delete("reference"),
        None,
        &observations,
    )
    .expect_err("stale alias target");

    assert!(matches!(error.kind, MemoryToolErrorKind::StaleRead { .. }));
    assert_eq!(repo.head().expect("head"), head);
    assert!(repo.dir.join("reference/one.md").exists());
}

#[cfg(unix)]
#[test]
fn direct_edit_of_a_target_read_through_an_alias_detects_a_concurrent_change() {
    use std::os::unix::fs::symlink;

    let (_temp, repo) = create_patch_fixture(&[("one.md", NOTE)]);
    let alias = repo.dir.join("alias.md");
    symlink("one.md", &alias).expect("create alias");
    repo.commit_write(&["alias.md"], "create alias", &test_author())
        .expect("commit alias");
    let mut observations = observe(&[&alias]);
    observations.aliases.insert(
        alias.clone(),
        alias.canonicalize().expect("canonical alias"),
    );
    run_memory_tool(
        &repo,
        &test_author(),
        &MemoryToolParams {
            command: Some("insert".into()),
            reason: "concurrent update".into(),
            file_path: Some("one.md".into()),
            insert_line: Some(1),
            insert_text: Some("concurrent".into()),
            ..Default::default()
        },
        None,
    )
    .expect("concurrent write");
    let head = repo.head().expect("head");

    let error = run_memory_tool_with_observations(
        &repo,
        &test_author(),
        &MemoryToolParams {
            command: Some("str_replace".into()),
            reason: "edit target".into(),
            file_path: Some("one.md".into()),
            old_string: Some("original".into()),
            new_string: Some("patched".into()),
            ..Default::default()
        },
        None,
        &observations,
    )
    .expect_err("stale target");

    assert!(matches!(error.kind, MemoryToolErrorKind::StaleRead { .. }));
    assert_eq!(repo.head().expect("head"), head);
}

#[cfg(unix)]
#[test]
fn stale_read_resolves_a_deleted_file_through_a_symlinked_parent() {
    use std::os::unix::fs::symlink;

    use crate::tools::observed_versions::stale_read;

    let temp = tempfile::tempdir().expect("tempdir");
    let real = temp.path().join("real");
    fs::create_dir(&real).expect("real dir");
    let file = real.join("a.md");
    fs::write(&file, NOTE).expect("note");
    let link = temp.path().join("link");
    symlink(&real, &link).expect("link dir");
    let observations = observe(&[&file.canonicalize().expect("canonical file")]);
    fs::remove_file(&file).expect("concurrent delete");

    let conflict = stale_read(&link.join("a.md"), &observations).expect("inspect");

    assert!(matches!(
        conflict.map(|error| error.kind),
        Some(MemoryToolErrorKind::StaleRead { actual: None, .. })
    ));
}

#[cfg(unix)]
#[test]
fn apply_patch_paths_classify_and_restore_a_refused_commit() {
    use std::os::unix::fs::PermissionsExt;

    use crate::tools::memory_apply_patch::run_memory_apply_patch;
    use crate::tools::memory_apply_patch_test_support::test_params;

    let patch = "*** Begin Patch\n*** Update File: note.md\n@@\n-original\n+changed\n*** End Patch";
    for direct in [false, true] {
        let (_temp, repo) = create_patch_fixture(&[("note.md", NOTE)]);
        let hook = repo.dir.join(".git/hooks/pre-commit");
        fs::create_dir_all(hook.parent().expect("hooks dir")).expect("hooks dir");
        fs::write(&hook, "#!/bin/sh\necho PATCH_HOOK_TOKEN >&2\nexit 1\n").expect("hook");
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("enable hook");
        let head = repo.head().expect("head");

        let error = if direct {
            run_memory_apply_patch(&repo, &test_params("patch", patch), None)
                .expect_err("refused patch")
        } else {
            run_memory_tool(
                &repo,
                &test_author(),
                &MemoryToolParams {
                    command: Some("apply_patch".into()),
                    reason: "patch".into(),
                    input: Some(patch.into()),
                    ..Default::default()
                },
                None,
            )
            .expect_err("refused patch")
        };

        assert_eq!(
            error.kind,
            MemoryToolErrorKind::CommitHookRefused,
            "{direct}"
        );
        assert!(error.message.contains("PATCH_HOOK_TOKEN"), "{direct}");
        assert_eq!(repo.head().expect("head"), head, "{direct}");
        assert_eq!(
            fs::read_to_string(repo.dir.join("note.md")).expect("note"),
            NOTE
        );
        assert_eq!(repo.status(&[] as &[&str]).expect("status").trim(), "");
    }
}
