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
    let root = tempfile::tempdir().expect("tempdir");
    let lock = root.path().join("daemon.lock");
    std::fs::write(&lock, "not-a-pid").expect("garbage");
    let stale = SystemTime::now() - STALE_LOCK_GRACE - Duration::from_secs(1);
    std::fs::File::options()
        .write(true)
        .open(&lock)
        .and_then(|file| file.set_modified(stale))
        .expect("age the lock");
    assert!(try_acquire_lock(&lock, 42).expect("io").is_some());
    assert_eq!(read_lock_pid(&lock), Some(42));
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
    assert_eq!(std::fs::read_dir(root.path()).expect("dir").count(), 0);
}

#[test]
fn parse_leading_int_matches_number_parse_int() {
    assert_eq!(parse_leading_int("123abc"), Some(123));
    assert_eq!(parse_leading_int("-7"), Some(-7));
    assert_eq!(parse_leading_int("abc"), None);
}
