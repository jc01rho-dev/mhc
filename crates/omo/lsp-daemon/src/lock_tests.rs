use super::*;
use pretty_assertions::assert_eq;
use std::cell::RefCell;

/// A pid far above any real pid table (Linux caps at 2^22, macOS at 99999).
const DEAD_PID: u32 = 2_147_483_000;

#[test]
fn current_process_is_alive() {
    assert!(is_process_alive(i64::from(std::process::id())));
}

#[test]
fn dead_and_invalid_pids_are_not_alive() {
    assert!(!is_process_alive(i64::from(DEAD_PID)));
    assert!(!is_process_alive(0));
    assert!(!is_process_alive(-5));
}

#[test]
fn free_path_writes_owner_pid_and_holds_lock() {
    let root = tempfile::tempdir().expect("tempdir");
    let lock = root.path().join("nested").join("daemon.lock");
    let handle = try_acquire_lock(&lock, std::process::id())
        .expect("io")
        .expect("acquired");
    assert_eq!(read_lock_pid(&lock), Some(i64::from(std::process::id())));
    assert!(try_acquire_lock(&lock, 1).expect("io").is_none());
    handle.release();
    assert!(!lock.exists());
}

#[test]
fn stale_lock_owned_by_dead_pid_is_reaped_and_acquired() {
    let root = tempfile::tempdir().expect("tempdir");
    let lock = root.path().join("daemon.lock");
    std::fs::write(&lock, format!("{DEAD_PID}\n")).expect("stale");
    let handle = try_acquire_lock(&lock, std::process::id()).expect("io");
    assert!(handle.is_some());
    assert_eq!(read_lock_pid(&lock), Some(i64::from(std::process::id())));
}

#[test]
fn garbage_lock_contents_are_reclaimed_after_the_grace_period() {
    for garbage in [&b"not-a-pid"[..], b"\xff\xfe\x00"] {
        let root = tempfile::tempdir().expect("tempdir");
        let lock = root.path().join("daemon.lock");
        std::fs::write(&lock, garbage).expect("garbage");
        assert!(try_acquire_lock(&lock, 42).expect("io").is_none());
        let stale = SystemTime::now() - STALE_LOCK_GRACE - Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(&lock)
            .and_then(|file| file.set_modified(stale))
            .expect("age the lock");
        assert!(try_acquire_lock(&lock, 42).expect("io").is_some());
        assert_eq!(read_lock_pid(&lock), Some(42));
    }
}

#[test]
fn fresh_unparseable_lock_stays_held() {
    let root = tempfile::tempdir().expect("tempdir");
    let lock = root.path().join("daemon.lock");
    std::fs::write(&lock, "partial").expect("partial");
    assert!(try_acquire_lock(&lock, 42).expect("io").is_none());
    assert_eq!(std::fs::read_to_string(&lock).expect("kept"), "partial");
}

#[test]
fn atomic_record_owned_by_dead_pid_is_reaped_without_grace() {
    let root = tempfile::tempdir().expect("tempdir");
    let lock = root.path().join("daemon.lock");
    std::fs::write(&lock, lock_record_line(DEAD_PID, "dead-owner")).expect("stale");
    assert!(
        try_acquire_lock(&lock, std::process::id())
            .expect("io")
            .is_some()
    );
    assert_eq!(read_lock_pid(&lock), Some(i64::from(std::process::id())));
}

#[test]
fn contender_during_publication_leaves_one_owner() {
    let root = tempfile::tempdir().expect("tempdir");
    let lock = root.path().join("daemon.lock");
    let contender = RefCell::new(None);
    let contend = |path: &Path| {
        *contender.borrow_mut() = try_acquire_lock(path, std::process::id()).expect("io");
    };
    let owner = try_acquire_lock_with(
        &lock,
        std::process::id(),
        &LockDependencies {
            before_write: Some(&contend),
            ..LockDependencies::default()
        },
    )
    .expect("io");
    assert!(owner.is_some());
    assert!(contender.borrow().is_none());
}

#[test]
fn contender_during_reap_cannot_become_a_second_owner() {
    let root = tempfile::tempdir().expect("tempdir");
    let lock = root.path().join("daemon.lock");
    std::fs::write(&lock, format!("{DEAD_PID}\n")).expect("stale");
    let contender = RefCell::new(None);
    let contend = |path: &Path| {
        *contender.borrow_mut() = try_acquire_lock(path, std::process::id()).expect("io");
    };
    let owner = try_acquire_lock_with(
        &lock,
        std::process::id(),
        &LockDependencies {
            after_reap_rename: Some(&contend),
            ..LockDependencies::default()
        },
    )
    .expect("io");
    assert!(owner.is_some());
    assert!(contender.borrow().is_none());
}

#[test]
fn old_handle_does_not_release_a_replacement_lock() {
    let root = tempfile::tempdir().expect("tempdir");
    let lock = root.path().join("daemon.lock");
    let first = try_acquire_lock(&lock, std::process::id())
        .expect("io")
        .expect("acquired");
    std::fs::remove_file(&lock).expect("replace");
    let second = try_acquire_lock(&lock, std::process::id())
        .expect("io")
        .expect("reacquired");
    first.release();
    assert!(lock.exists());
    second.release();
    assert_eq!(names_in(root.path()), ["daemon.lock.mutation"]);
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("dir")
        .map(|entry| entry.expect("entry").file_name().to_string_lossy().into())
        .collect();
    names.sort();
    names
}

#[test]
fn a_held_guard_refuses_starters_and_keeps_the_lock_it_guards() {
    let root = tempfile::tempdir().expect("tempdir");
    let lock = root.path().join("daemon.lock");
    let handle = try_acquire_lock(&lock, std::process::id())
        .expect("io")
        .expect("acquired");
    let guard = acquire_mutation_guard(&lock).expect("io").expect("guard");

    assert!(acquire_mutation_guard(&lock).expect("io").is_none());
    handle.release();
    assert!(lock.exists());

    drop(guard);
    handle.release();
    assert!(!lock.exists());
}

#[test]
fn a_guard_file_left_by_a_dead_or_older_process_does_not_block() {
    let root = tempfile::tempdir().expect("tempdir");
    let lock = root.path().join("daemon.lock");
    // The pid-file guard of the TS daemon: even a live pid in it holds nothing.
    std::fs::write(
        with_suffix(&lock, ".mutation"),
        lock_record_line(std::process::id(), "left-behind"),
    )
    .expect("guard file");
    assert!(try_acquire_lock(&lock, 42).expect("io").is_some());
}

#[test]
fn a_lock_published_by_someone_else_is_left_alone() {
    let root = tempfile::tempdir().expect("tempdir");
    let lock = root.path().join("daemon.lock");
    let other = lock_record_line(std::process::id(), "other-owner");
    let publish = |path: &Path| std::fs::write(path, &other).expect("publish");
    let owner = try_acquire_lock_with(
        &lock,
        std::process::id(),
        &LockDependencies {
            before_write: Some(&publish),
            ..LockDependencies::default()
        },
    )
    .expect("io");
    assert!(owner.is_none());
    assert_eq!(std::fs::read_to_string(&lock).expect("kept"), other);
    assert_eq!(
        names_in(root.path()),
        ["daemon.lock", "daemon.lock.mutation"]
    );
}

#[test]
fn a_record_that_changed_since_it_was_read_is_put_back() {
    let root = tempfile::tempdir().expect("tempdir");
    let lock = root.path().join("daemon.lock");
    std::fs::write(&lock, lock_record_line(DEAD_PID, "inspected")).expect("inspected");
    let inspected = read_lock_snapshot(&lock).expect("io").expect("snapshot");
    let newer = lock_record_line(std::process::id(), "newer");
    std::fs::write(&lock, &newer).expect("newer");

    let removed =
        remove_path_matching(&lock, &inspected, None, &LockDependencies::default()).expect("io");

    assert!(!removed);
    assert_eq!(std::fs::read_to_string(&lock).expect("restored"), newer);
    assert_eq!(names_in(root.path()), ["daemon.lock"]);
}

#[test]
fn racing_starters_over_a_dead_owner_leave_one_owner() {
    const STARTERS: usize = 16;
    let root = tempfile::tempdir().expect("tempdir");
    let lock = root.path().join("daemon.lock");
    std::fs::write(&lock, lock_record_line(DEAD_PID, "dead-owner")).expect("stale");
    let start = std::sync::Barrier::new(STARTERS);
    let owners: Vec<LockHandle> = std::thread::scope(|scope| {
        let starters: Vec<_> = (0..STARTERS)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    try_acquire_lock(&lock, std::process::id()).expect("io")
                })
            })
            .collect();
        starters
            .into_iter()
            .filter_map(|starter| starter.join().expect("starter"))
            .collect()
    });
    let [owner] = owners.as_slice() else {
        panic!("{} owners", owners.len());
    };
    owner.release();
    assert!(!lock.exists());
}

#[test]
fn releasing_after_the_directory_is_gone_is_not_an_error() {
    let root = tempfile::tempdir().expect("tempdir");
    let directory = root.path().join("version");
    let handle = try_acquire_lock(&directory.join("daemon.lock"), 42)
        .expect("io")
        .expect("acquired");
    std::fs::remove_dir_all(&directory).expect("remove");
    handle.try_release().expect("nothing left to release");
}

#[test]
fn parse_leading_int_matches_number_parse_int() {
    assert_eq!(parse_leading_int("123abc"), Some(123));
    assert_eq!(parse_leading_int("-7"), Some(-7));
    assert_eq!(parse_leading_int("abc"), None);
}
