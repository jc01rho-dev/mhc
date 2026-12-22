//! Port of the three `order "sorted" on the walk backend` cases from senpi
//! `test/glob-sorted-limit.test.ts` (omo-relay-daemon#1508). The `createSmallest` cases are already unit
//! tests in `src/files/smallest.rs`, and this crate has no fd backend.
#![allow(clippy::unwrap_used)]

mod common;

use common::Fixture;
use maho_machine_ops::{GlobOrder, GlobRequest};

/// A fresh tempdir holding `files` empty `.ts` files, `per_dir` per `d###` directory: file `i` lives at
/// `d{i / per_dir:03}/{i:05}.ts`. The returned [`tempfile::TempDir`] owns the tree and deletes it on drop.
fn tree(files: usize, per_dir: usize) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    for i in 0..files {
        let dir = root.path().join(format!("d{:03}", i / per_dir));
        if i % per_dir == 0 {
            std::fs::create_dir_all(&dir).unwrap();
        }
        std::fs::write(dir.join(format!("{i:05}.ts")), "").unwrap();
    }
    root
}

#[tokio::test]
async fn a_2001_file_tree_over_41_directories_answers_the_same_two_smallest_paths_on_every_run() {
    let f = Fixture::create();
    let tree = tree(2001, 49);
    let root = tree.path();
    let ctx = f.ctx_rooted(root);
    let expected = vec![
        root.join("d000").join("00000.ts"),
        root.join("d000").join("00001.ts"),
    ];

    for _ in 0..3 {
        let result = f
            .ops
            .files
            .glob(
                &GlobRequest {
                    pattern: "*.ts".into(),
                    cwd: Some(root.to_path_buf()),
                    limit: Some(2),
                    order: GlobOrder::Sorted,
                },
                &ctx,
            )
            .await
            .unwrap();
        assert!(result.truncated);
        let paths: Vec<_> = result
            .entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        assert_eq!(paths, expected);
    }
}

#[tokio::test]
async fn limit_0_answers_no_entries_truncated_only_when_a_match_exists() {
    let f = Fixture::create();
    let tree = tree(3, 10);
    let root = tree.path();
    let ctx = f.ctx_rooted(root);

    let some = f
        .ops
        .files
        .glob(
            &GlobRequest {
                pattern: "*.ts".into(),
                cwd: Some(root.to_path_buf()),
                limit: Some(0),
                order: GlobOrder::Sorted,
            },
            &ctx,
        )
        .await
        .unwrap();
    assert!(some.entries.is_empty());
    assert!(some.truncated);

    let none = f
        .ops
        .files
        .glob(
            &GlobRequest {
                pattern: "*.md".into(),
                cwd: Some(root.to_path_buf()),
                limit: Some(0),
                order: GlobOrder::Sorted,
            },
            &ctx,
        )
        .await
        .unwrap();
    assert!(none.entries.is_empty());
    assert!(!none.truncated);
}

#[tokio::test]
async fn matches_that_fit_in_the_limit_answer_all_of_them_sorted_not_truncated() {
    let f = Fixture::create();
    let tree = tree(5, 2);
    let root = tree.path();
    let ctx = f.ctx_rooted(root);

    let result = f
        .ops
        .files
        .glob(
            &GlobRequest {
                pattern: "*.ts".into(),
                cwd: Some(root.to_path_buf()),
                limit: Some(10),
                order: GlobOrder::Sorted,
            },
            &ctx,
        )
        .await
        .unwrap();

    let paths: Vec<_> = result
        .entries
        .iter()
        .map(|entry| entry.path.clone())
        .collect();
    let mut sorted = paths.clone();
    sorted.sort();
    assert_eq!(paths, sorted);
    assert_eq!(paths.len(), 5);
    assert!(!result.truncated);
}
