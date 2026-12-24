use std::fs;

use super::*;

const NOTE: &str = "---\ndescription: a leaked note\n---\nLeaked.\n";

struct Store {
    _dir: tempfile::TempDir,
    repo: GitMemoryRepo,
    locks: std::path::PathBuf,
}

fn author() -> GitCommitAuthor {
    GitCommitAuthor {
        agent_id: "agent".into(),
        author_name: "Agent".into(),
        author_email: None,
    }
}

fn store() -> Store {
    let dir = tempfile::tempdir().expect("dir");
    let paths = crate::identity::layout::build_identity_paths(dir.path(), "agent");
    fs::create_dir_all(&paths.locks).expect("locks");
    let repo = GitMemoryRepo::open(&paths.repo, "agent").expect("open");
    repo.init(None).expect("init");
    Store {
        _dir: dir,
        repo,
        locks: paths.locks,
    }
}

fn write(store: &Store, path: &str, text: &str) -> SystemTime {
    let target = store.repo.dir.join(path);
    fs::create_dir_all(target.parent().expect("parent")).expect("dir");
    fs::write(&target, text).expect("write");
    fs::metadata(&target)
        .and_then(|metadata| metadata.modified())
        .expect("mtime")
}

fn settle(store: &Store, now: SystemTime) -> ParentState {
    settle_parent(&store.repo, &store.locks, &author(), now).expect("settle")
}

fn status(store: &Store) -> String {
    store.repo.status(&[] as &[&str]).expect("status")
}

#[test]
fn a_stale_valid_leak_is_committed() {
    let store = store();
    let before = store.repo.head().expect("head");
    let written = write(&store, "system/leak.md", NOTE);

    let state = settle(&store, written + RECOVERY_AGE);

    assert_eq!(
        state,
        ParentState::Recovered {
            paths: vec!["system/leak.md".into()]
        }
    );
    assert_eq!(status(&store), "");
    assert_ne!(store.repo.head().expect("head"), before);
}

#[test]
fn a_fresh_edit_is_left_alone() {
    let store = store();
    let before = store.repo.head().expect("head");
    let written = write(&store, "system/leak.md", NOTE);

    let state = settle(&store, written + Duration::from_secs(1));

    assert_eq!(
        state,
        ParentState::Dirty {
            paths: vec!["system/leak.md".into()]
        }
    );
    assert_eq!(store.repo.head().expect("head"), before);
}

#[test]
fn one_unrecoverable_change_keeps_every_change_uncommitted() {
    for (path, text) in [
        ("stray.md", NOTE),
        ("system/no-description.md", "No frontmatter.\n"),
    ] {
        let store = store();
        let before = store.repo.head().expect("head");
        write(&store, "system/leak.md", NOTE);
        let written = write(&store, path, text);

        let state = settle(&store, written + RECOVERY_AGE);

        assert!(
            matches!(state, ParentState::Dirty { .. }),
            "{path}: {state:?}"
        );
        assert_eq!(store.repo.head().expect("head"), before, "{path}");
    }
}

#[test]
fn a_leaked_rewrite_of_a_read_only_block_is_not_committed() {
    let store = store();
    write(
        &store,
        "system/locked.md",
        "---\ndescription: locked\nread_only: true\n---\nKept.\n",
    );
    store
        .repo
        .commit_write(&["system/locked.md"], "lock", &author())
        .expect("commit");
    let written = write(&store, "system/locked.md", NOTE);

    let state = settle(&store, written + RECOVERY_AGE);

    assert_eq!(
        state,
        ParentState::Dirty {
            paths: vec!["system/locked.md".into()]
        }
    );
}

#[test]
fn a_checkout_with_converted_line_endings_counts_as_clean() {
    let store = store();
    write(&store, "system/note.md", NOTE);
    store
        .repo
        .commit_write(&["system/note.md"], "note", &author())
        .expect("commit");
    let written = write(&store, "system/note.md", &NOTE.replace('\n', "\r\n"));

    let state = settle(&store, written + RECOVERY_AGE);

    assert_eq!(state, ParentState::Clean);
    assert_eq!(
        fs::read_to_string(store.repo.dir.join("system/note.md")).expect("read"),
        NOTE
    );
}

fn commit(store: &Store, path: &str, text: &str) {
    write(store, path, text);
    store
        .repo
        .commit_write(&[path], "fixture", &author())
        .expect("commit");
}

fn run_git(store: &Store, args: &[&str]) -> String {
    git(&store.repo, args).expect("git")
}

/// Path and whether it still holds content, for every change, in path order.
fn parsed(store: &Store) -> Vec<(String, bool)> {
    let mut found: Vec<_> = changes(&store.repo)
        .expect("status")
        .into_iter()
        .map(|change| (change.path, change.content))
        .collect();
    found.sort();
    found
}

#[test]
fn a_refused_commit_leaves_nothing_staged() {
    let store = store();
    let before = store.repo.head().expect("head");
    let written = write(
        &store,
        "system/leak.md",
        &format!("{NOTE}the key is AKIAABCDEFGHIJKLMNOP\n"),
    );

    let state = settle(&store, written + RECOVERY_AGE);

    assert_eq!(
        state,
        ParentState::Dirty {
            paths: vec!["system/leak.md".into()]
        }
    );
    assert_eq!(run_git(&store, &["diff", "--cached", "--name-only"]), "");
    assert_eq!(store.repo.head().expect("head"), before);
}

#[test]
fn an_unreadable_committed_version_keeps_the_rewrite_uncommitted() {
    let store = store();
    commit(&store, "system/broken.md", "No frontmatter.\n");
    let written = write(&store, "system/broken.md", NOTE);

    let state = settle(&store, written + RECOVERY_AGE);

    assert_eq!(
        state,
        ParentState::Dirty {
            paths: vec!["system/broken.md".into()]
        }
    );
}

#[test]
fn staging_that_cancels_out_leaves_the_repository_clean() {
    let store = store();
    commit(&store, "system/note.md", NOTE);
    let before = store.repo.head().expect("head");
    write(&store, "system/note.md", &format!("{NOTE}Staged.\n"));
    run_git(&store, &["add", "--", "system/note.md"]);
    let written = write(&store, "system/note.md", NOTE);

    let state = settle(&store, written + RECOVERY_AGE);

    assert_eq!(state, ParentState::Clean);
    assert_eq!(status(&store), "");
    assert_eq!(store.repo.head().expect("head"), before);
}

#[test]
fn a_deleted_note_holds_no_content() {
    let store = store();
    commit(&store, "system/gone.md", NOTE);
    fs::remove_file(store.repo.dir.join("system/gone.md")).expect("remove");

    assert_eq!(parsed(&store), [("system/gone.md".to_owned(), false)]);
}

#[test]
fn a_staged_rename_reports_the_destination_and_the_source() {
    let store = store();
    run_git(&store, &["config", "status.renames", "true"]);
    commit(&store, "system/old.md", NOTE);
    run_git(&store, &["mv", "system/old.md", "system/new.md"]);

    assert_eq!(
        parsed(&store),
        [
            ("system/new.md".to_owned(), false),
            ("system/old.md".to_owned(), false)
        ]
    );
    assert_eq!(
        settle(&store, SystemTime::now() + RECOVERY_AGE),
        ParentState::Dirty {
            paths: vec!["system/new.md".into(), "system/old.md".into()]
        }
    );
}

#[test]
fn a_staged_copy_consumes_its_source_record() {
    let store = store();
    run_git(&store, &["config", "status.renames", "copies"]);
    commit(&store, "system/source.md", NOTE);
    write(&store, "system/copy.md", NOTE);
    write(&store, "system/source.md", &format!("{NOTE}More.\n"));
    run_git(&store, &["add", "-A"]);

    // The source is listed twice: as where the copy came from and as modified.
    assert_eq!(
        parsed(&store),
        [
            ("system/copy.md".to_owned(), false),
            ("system/source.md".to_owned(), false),
            ("system/source.md".to_owned(), true)
        ]
    );
}

#[test]
fn colliding_merge_entries_hold_no_content() {
    let store = store();
    commit(&store, "system/both.md", NOTE);
    run_git(&store, &["checkout", "-q", "-b", "side"]);
    commit(&store, "system/both.md", &format!("{NOTE}Side.\n"));
    commit(&store, "system/added.md", &format!("{NOTE}Side.\n"));
    run_git(&store, &["checkout", "-q", "main"]);
    commit(&store, "system/both.md", &format!("{NOTE}Main.\n"));
    commit(&store, "system/added.md", &format!("{NOTE}Main.\n"));
    let merge = store
        .repo
        .exec()
        .run_in(&store.repo.dir, &["merge", "--no-ff", "side"])
        .expect("git");
    assert_ne!(merge.code, 0, "{}", merge.stdout);

    assert_eq!(
        parsed(&store),
        [
            ("system/added.md".to_owned(), false),
            ("system/both.md".to_owned(), false)
        ]
    );
}

#[cfg(unix)]
#[test]
fn a_symlinked_file_or_directory_is_never_recovered() {
    use std::os::unix::fs::symlink;
    let store = store();
    let outside = store._dir.path().join("outside");
    fs::create_dir_all(&outside).expect("dir");
    fs::write(outside.join("note.md"), NOTE).expect("write");
    write(&store, "system/own.md", NOTE);
    symlink(
        outside.join("note.md"),
        store.repo.dir.join("system/linked.md"),
    )
    .expect("file link");
    symlink(&outside, store.repo.dir.join("system/linked")).expect("directory link");
    let later = SystemTime::now() + RECOVERY_AGE * 2;
    // Asked directly: git status never lists a file below a symlinked directory.
    let recovers = |path: &str| {
        let change = Change {
            path: path.to_owned(),
            content: true,
            in_head: false,
        };
        recoverable(&store.repo, &change, later)
    };

    assert!(recovers("system/own.md"));
    assert!(!recovers("system/linked.md"));
    assert!(!recovers("system/linked/note.md"));
}
