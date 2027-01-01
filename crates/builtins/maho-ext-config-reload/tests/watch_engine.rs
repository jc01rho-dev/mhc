use maho_ext_config_reload::watch_engine::*;
use std::fs;
fn target(path: &std::path::Path) -> WatchTarget {
    WatchTarget {
        id: "fixture".into(),
        kind: WatchKind::DirRecursive,
        path: path.into(),
        allow_list: None,
        filter: None,
        directory_filter: None,
    }
}
#[test]
fn hash_gate_tracks_creation_edit_deletion_and_close() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("settings.json");
    let mut engine = ConfigReloadWatchEngine::new(vec![target(root.path())]).unwrap();
    fs::write(&file, "one").unwrap();
    assert_eq!(
        engine.evaluate().unwrap().created,
        std::slice::from_ref(&file)
    );
    assert!(engine.evaluate().unwrap().changed_paths.is_empty());
    fs::write(&file, "two").unwrap();
    let edit = engine.evaluate().unwrap();
    assert_eq!(edit.changed_paths, std::slice::from_ref(&file));
    assert!(edit.created.is_empty());
    fs::remove_file(&file).unwrap();
    assert_eq!(
        engine.evaluate().unwrap().deleted,
        std::slice::from_ref(&file)
    );
    engine.close();
    fs::write(file, "three").unwrap();
    assert!(engine.evaluate().unwrap().changed_paths.is_empty());
}
#[test]
#[cfg(unix)]
fn scan_omits_symlinks_dependencies_and_unallowed_dot_directories() {
    let root = tempfile::tempdir().unwrap();
    for dir in ["node_modules", ".git", ".hidden", "nested"] {
        fs::create_dir(root.path().join(dir)).unwrap();
        fs::write(root.path().join(dir).join("file"), "fixture").unwrap();
    }
    std::os::unix::fs::symlink(root.path().join("nested"), root.path().join("alias")).unwrap();
    let engine = ConfigReloadWatchEngine::new(vec![target(root.path())]).unwrap();
    // Row 149 review: the child loop no longer skips a symlink outright, but this fixture's only
    // link ("alias") points at a directory, which scan_entry leaves unwatched (only a file target
    // is followed), so the baseline still holds exactly the one regular file's hash.
    assert_eq!(engine.get_baseline_snapshot().len(), 1);
    assert!(
        !engine
            .get_baseline_snapshot()
            .keys()
            .any(|key| key.to_string_lossy().contains("alias")),
        "a directory link is not hashed: {:?}",
        engine.get_baseline_snapshot().keys().collect::<Vec<_>>()
    );
    assert_eq!(engine.watched_directories().len(), 2);
}
/// A link inside a target reached through a symlinked ancestor (a symlinked workspace, macOS
/// `/tmp -> private/tmp`) must not watch the filesystem root or subscribe the same directory twice.
#[cfg(unix)]
#[test]
fn link_directories_skip_ancestor_links_root_and_normalized_duplicates() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let real_root = root.path().join("real");
    fs::create_dir(&real_root).unwrap();
    let alias = root.path().join("alias");
    std::os::unix::fs::symlink(&real_root, &alias).unwrap();
    let real_file = outside.path().join("settings.json");
    fs::write(&real_file, "one").unwrap();
    std::os::unix::fs::symlink(&real_file, real_root.join("settings.json")).unwrap();
    let engine = ConfigReloadWatchEngine::new(vec![WatchTarget {
        id: "json".into(),
        kind: WatchKind::Dir,
        path: alias.clone(),
        allow_list: Some(vec!["settings.json".into()]),
        filter: None,
        directory_filter: None,
    }])
    .unwrap();
    let linked = engine.link_directories();
    assert!(
        linked.iter().all(|directory| directory.parent().is_some()),
        "the filesystem root must never be watched: {linked:?}"
    );
    let canonical_outside = fs::canonicalize(outside.path()).unwrap();
    assert_eq!(
        linked,
        std::collections::BTreeSet::from([canonical_outside.clone()])
    );
    let link = alias.join("settings.json");
    let canonical_target = canonical_outside.join("settings.json");
    assert!(engine.event_paths(&real_file).contains(&link));
    assert!(engine.event_paths(&canonical_target).contains(&link));
    assert!(engine.event_paths(&link).contains(&link));
    assert!(
        engine
            .watched_directories()
            .iter()
            .all(|directory| directory.parent().is_some()),
        "no watched directory may be the filesystem root"
    );
}
/// senpi#7796 (ledger row 149) review: a symlinked settings file is followed to its regular-file target and
/// watched there, so a changed target reloads; a link to a directory or a dangling link is not watched.
#[test]
#[cfg(unix)]
fn a_symlinked_file_is_followed_and_a_dangling_or_directory_link_is_not() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target_file = outside.path().join("settings.json");
    fs::write(&target_file, "{\"a\":1}").unwrap();
    let link = root.path().join("settings.json");
    std::os::unix::fs::symlink(&target_file, &link).unwrap();
    let dir_link = root.path().join("linked-dir");
    std::os::unix::fs::symlink(outside.path(), &dir_link).unwrap();
    let dangling = root.path().join("dangling.json");
    std::os::unix::fs::symlink(outside.path().join("gone.json"), &dangling).unwrap();

    let mut engine = ConfigReloadWatchEngine::new(vec![target(root.path())]).unwrap();
    // The file link is hashed (watched); the directory and dangling links are not.
    assert_eq!(
        engine.get_baseline_snapshot().len(),
        1,
        "only the symlinked file is watched"
    );
    engine.close();
}

#[test]
fn scan_reports_bad_path_and_continues_other_targets() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("file");
    fs::write(&file, "fixture").unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let invalid = file.join("child");
    let engine = ConfigReloadWatchEngine::with_error_listener(
        vec![target(&invalid), target(root.path())],
        std::sync::Arc::new(move |error| {
            sender.send((error.message, error.path)).unwrap();
        }),
    )
    .unwrap();
    assert_eq!(receiver.try_recv().unwrap().1, invalid);
    assert_eq!(engine.get_baseline_snapshot().len(), 1);
}
#[test]
fn affected_scan_preserves_unobserved_siblings_until_their_event() {
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("first");
    let second = root.path().join("second");
    fs::write(&first, "old").unwrap();
    fs::write(&second, "old").unwrap();
    let mut engine = ConfigReloadWatchEngine::new(vec![target(root.path())]).unwrap();
    fs::write(&first, "new").unwrap();
    fs::write(&second, "new").unwrap();
    assert_eq!(
        engine
            .evaluate_affected(&std::collections::BTreeSet::from([first.clone()]))
            .unwrap()
            .changed_paths,
        [first]
    );
    assert_eq!(engine.evaluate().unwrap().changed_paths, [second]);
}
#[test]
fn watch_roots_normalize_dot_segments_before_snapshot_keys() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("nested")).unwrap();
    let file = root.path().join("file");
    fs::write(&file, "fixture").unwrap();
    let engine =
        ConfigReloadWatchEngine::new(vec![target(&root.path().join("nested/.."))]).unwrap();
    assert!(engine.get_baseline_snapshot().contains_key(&file));
    assert!(engine.watched_directories().contains(root.path()));
}
#[test]
fn injected_hash_scans_only_the_observed_file() {
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("first");
    fs::write(&first, "fixture").unwrap();
    fs::write(root.path().join("second"), "fixture").unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut engine = ConfigReloadWatchEngine::with_hash_file(
        vec![target(root.path())],
        None,
        std::sync::Arc::new(move |path| {
            sender.send(path.to_path_buf()).unwrap();
            Ok("hash".into())
        }),
    )
    .unwrap();
    assert_eq!(receiver.try_iter().count(), 2);
    assert!(
        engine
            .evaluate_affected(&std::collections::BTreeSet::from([first.clone()]))
            .unwrap()
            .changed_paths
            .is_empty()
    );
    assert_eq!(receiver.try_iter().collect::<Vec<_>>(), [first]);
}
#[test]
fn event_filename_normalization_accepts_internal_parent_segments_only() {
    use std::path::{Path, PathBuf};
    assert_eq!(
        normalize_relative_path(Path::new("nested/../file")),
        Some(PathBuf::from("file"))
    );
    assert_eq!(
        normalize_relative_path(Path::new("./file")),
        Some(PathBuf::from("file"))
    );
    for rejected in [".", "..", "../file", "nested/../../file", "/file"] {
        assert!(normalize_relative_path(Path::new(rejected)).is_none());
    }
}
#[test]
fn failing_error_reporter_does_not_abort_scan() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("file");
    fs::write(&file, "fixture").unwrap();
    let engine = ConfigReloadWatchEngine::with_error_listener(
        vec![target(&file.join("child")), target(root.path())],
        std::sync::Arc::new(|_| panic!("fixture reporter failure")),
    )
    .unwrap();
    assert_eq!(engine.get_baseline_snapshot().len(), 1);
}
