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
