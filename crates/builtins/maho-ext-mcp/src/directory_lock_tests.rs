use super::{DirectoryLock, DirectoryLockOptions};
use std::time::{Duration, Instant};

const NO_WAIT: DirectoryLockOptions = DirectoryLockOptions {
    retries: 0,
    ..DirectoryLockOptions::GRANTS
};

#[test]
fn holds_a_directory_and_removes_it_on_release() {
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("state.json.lock");
    let lock = DirectoryLock::acquire(&path, &NO_WAIT).expect("lock");
    assert!(path.is_dir());
    assert!(DirectoryLock::acquire(&path, &NO_WAIT).is_err());
    lock.ensure_owned().expect("owned");
    drop(lock);
    assert!(!path.exists());
    drop(DirectoryLock::acquire(&path, &NO_WAIT).expect("reacquired"));
}

#[test]
fn breaks_a_stale_directory_but_not_a_fresh_one() {
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("state.json.lock");
    std::fs::create_dir(&path).expect("abandoned lock");
    let stale = DirectoryLockOptions {
        stale: Duration::from_secs(1),
        ..NO_WAIT
    };
    assert!(
        DirectoryLock::acquire(&path, &stale).is_err(),
        "a fresh lock is respected"
    );
    filetime_in_past(&path);
    assert!(DirectoryLock::acquire(&path, &NO_WAIT).is_err());
    drop(DirectoryLock::acquire(&path, &stale).expect("stale lock broken"));
}

#[test]
fn replaces_an_unheld_legacy_file_lock() {
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("state.json.lock");
    std::fs::write(&path, b"").expect("legacy file lock");
    let lock = DirectoryLock::acquire(&path, &NO_WAIT).expect("legacy file cleared");
    assert!(path.is_dir());
    drop(lock);
}

#[test]
fn waits_on_a_legacy_file_lock_another_process_holds() {
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("state.json.lock");
    let legacy = std::fs::File::create(&path).expect("legacy file lock");
    legacy.lock().expect("older build holds it");
    let error = DirectoryLock::acquire(&path, &NO_WAIT)
        .err()
        .expect("held legacy lock");
    assert!(error.to_string().contains(&path.display().to_string()));
    assert!(path.is_file());
    legacy.unlock().expect("unlock");
    drop(legacy);
    drop(DirectoryLock::acquire(&path, &NO_WAIT).expect("released legacy lock"));
}

#[test]
fn a_replaced_directory_is_no_longer_owned() {
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("state.json.lock");
    let lock = DirectoryLock::acquire(&path, &NO_WAIT).expect("lock");
    std::fs::remove_dir(&path).expect("broken by another process");
    std::fs::create_dir(&path).expect("taken by another process");
    // A different mtime is how proper-lockfile tells a replacement from the directory it holds.
    filetime_in_past(&path);
    assert!(lock.ensure_owned().is_err());
    drop(lock);
    assert!(
        path.is_dir(),
        "a lost lock must not delete the new holder's directory"
    );
}

/// senpi#6431: a holder takes its lock directory away only while the owner token beside it is still its own.
#[test]
fn a_holder_whose_token_was_replaced_removes_nothing_of_the_next_writers() {
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("state.json.lock");
    let owner = root.path().join("state.json.lock.owner");
    let lock = DirectoryLock::acquire(&path, &NO_WAIT).expect("lock");
    assert!(
        owner.is_file(),
        "the holder leaves its token beside the lock"
    );
    // The next writer took the lock over after a stale break and left its own token.
    std::fs::write(&owner, "next-writer").expect("foreign token");
    drop(lock);
    assert!(path.is_dir(), "the next writer's directory stays");
    assert_eq!(
        std::fs::read_to_string(&owner).expect("token"),
        "next-writer"
    );
}

#[test]
fn releasing_a_lock_removes_its_own_token_with_the_directory() {
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("state.json.lock");
    let lock = DirectoryLock::acquire(&path, &NO_WAIT).expect("lock");
    drop(lock);
    assert!(!path.exists());
    assert!(!root.path().join("state.json.lock.owner").exists());
}

fn filetime_in_past(path: &std::path::Path) {
    let past = std::time::SystemTime::now() - Duration::from_secs(5);
    super::open_directory(path)
        .expect("directory handle")
        .set_times(std::fs::FileTimes::new().set_modified(past))
        .expect("set mtime");
}

#[test]
fn the_heartbeat_keeps_a_held_lock_fresh() {
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("state.json.lock");
    let short = DirectoryLockOptions {
        stale: Duration::from_millis(300),
        ..NO_WAIT
    };
    let lock = DirectoryLock::acquire(&path, &short).expect("lock");
    // Elapsed time is the behaviour under test, so the wait ends on the observed mtime refresh
    // instead of a sleep that has to guess how many stale windows it covers. Three refreshes is
    // more than a full stale window, which is what would let another process break the lock.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = super::modified(&path).expect("mtime");
    for refreshes in 1..=3 {
        let mut current = seen;
        while current == seen {
            assert!(
                Instant::now() < deadline,
                "the heartbeat stopped refreshing the lock after {refreshes} refreshes"
            );
            std::thread::park_timeout(Duration::from_millis(1));
            current = super::modified(&path).expect("mtime");
        }
        seen = current;
    }
    lock.ensure_owned()
        .expect("still owned after several stale windows");
    assert!(
        DirectoryLock::acquire(&path, &short).is_err(),
        "a live lock is not broken"
    );
}

#[test]
fn a_waiting_writer_takes_the_lock_once_it_is_released() {
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("state.json.lock");
    let held = DirectoryLock::acquire(&path, &NO_WAIT).expect("first holder");
    let (started, waiting) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn({
        let path = path.clone();
        move || {
            started.send(()).expect("started");
            DirectoryLock::acquire(&path, &DirectoryLockOptions::GRANTS).map(drop)
        }
    });
    waiting.recv().expect("waiter running");
    drop(held);
    waiter
        .join()
        .expect("waiter")
        .expect("acquired after release");
}
