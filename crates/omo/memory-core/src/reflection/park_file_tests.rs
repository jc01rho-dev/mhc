//! File-backed cases from `reflection/reservation-park.test.ts`.

use super::{
    PARK_FILENAME, ReflectionParkFile, ReflectionParkFileError, read_reflection_park_file,
};
use crate::reflection::machine::{
    ReflectionOutcome, ReflectionRequest, ReflectionTrigger, ReservedRun,
};
use crate::reflection::park::{ReflectionFailureSignal, ReflectionParkState};

fn run(trigger: ReflectionTrigger) -> ReservedRun {
    ReservedRun {
        run_id: "run-1".to_owned(),
        request: ReflectionRequest {
            trigger,
            origin: None,
            conversation_ids: vec!["conversation".to_owned()],
            snapshots: Vec::new(),
            focus: None,
            recent_n: None,
            target_doc: None,
        },
        reserved_at: None,
        launcher_pid: None,
        launcher_machine_id: None,
        launcher_hostname: None,
        launcher_process_start: None,
    }
}

fn deterministic_failure() -> ReflectionFailureSignal {
    ReflectionFailureSignal {
        fingerprint: "spawn_failed:model".to_owned(),
        retryable: false,
        definitive: false,
        reason: Some("spawn_failed".to_owned()),
        detail: Some("model".to_owned()),
    }
}

#[test]
fn unreadable_state_is_reported_to_status_and_recovered_by_scheduler() {
    let root = tempfile::tempdir().unwrap();
    let file = ReflectionParkFile::new(root.path());
    assert_eq!(file.read().unwrap(), ReflectionParkState::default());
    for corrupt in ["{not json", r#"{"version":2,"streak":3}"#] {
        std::fs::write(root.path().join(PARK_FILENAME), corrupt).unwrap();
        assert!(matches!(
            read_reflection_park_file(root.path()),
            Err(ReflectionParkFileError::InvalidJson(_) | ReflectionParkFileError::InvalidState(_))
        ));
        assert_eq!(file.read().unwrap(), ReflectionParkState::default());
        let next = file
            .transition(
                Some(&run(ReflectionTrigger::StepCount)),
                "run-1",
                ReflectionOutcome::Failed,
                Some(&deterministic_failure()),
                "2026-09-15T06:00:00.000Z",
            )
            .unwrap();
        assert_eq!(next.state.streak, 1.0);
        assert_eq!(read_reflection_park_file(root.path()).unwrap(), next.state);
    }
}

#[test]
fn automatic_failures_park_once_and_success_removes_the_file() {
    let root = tempfile::tempdir().unwrap();
    let file = ReflectionParkFile::new(root.path());
    let active = run(ReflectionTrigger::StepCount);
    for index in 1..=4 {
        let transition = file
            .transition(
                Some(&active),
                &format!("run-{index}"),
                ReflectionOutcome::Failed,
                Some(&deterministic_failure()),
                "2026-09-15T06:00:00.000Z",
            )
            .unwrap();
        assert_eq!(transition.parked, index >= 3);
        assert_eq!(transition.just_parked, index == 3);
        assert_eq!(file.read().unwrap(), transition.state);
    }
    let result = file
        .transition(
            Some(&run(ReflectionTrigger::Manual)),
            "manual",
            ReflectionOutcome::Merged,
            None,
            "2026-09-15T06:01:00.000Z",
        )
        .unwrap();
    assert_eq!(result.state, ReflectionParkState::default());
    assert!(!result.parked);
    assert!(!root.path().join(PARK_FILENAME).exists());
}

#[test]
fn manual_failure_and_dirty_parent_leave_prior_park_state_unchanged() {
    let root = tempfile::tempdir().unwrap();
    let file = ReflectionParkFile::new(root.path());
    let automatic = run(ReflectionTrigger::StepCount);
    let before = file
        .transition(
            Some(&automatic),
            "run-1",
            ReflectionOutcome::Failed,
            Some(&deterministic_failure()),
            "2026-09-15T06:00:00.000Z",
        )
        .unwrap()
        .state;
    for (active, outcome) in [
        (run(ReflectionTrigger::Manual), ReflectionOutcome::Failed),
        (automatic.clone(), ReflectionOutcome::ParentDirty),
    ] {
        let result = file
            .transition(
                Some(&active),
                "run-2",
                outcome,
                Some(&deterministic_failure()),
                "2026-09-15T06:01:00.000Z",
            )
            .unwrap();
        assert_eq!(result.state, before);
        assert_eq!(file.read().unwrap(), before);
    }
}

#[test]
fn all_entries_dropped_no_changes_leaves_prior_park_state_unchanged() {
    let root = tempfile::tempdir().unwrap();
    let file = ReflectionParkFile::new(root.path());
    let automatic = run(ReflectionTrigger::StepCount);
    let before = file
        .transition(
            Some(&automatic),
            "run-1",
            ReflectionOutcome::Failed,
            Some(&deterministic_failure()),
            "2026-09-15T06:00:00.000Z",
        )
        .unwrap()
        .state;
    let kept = file
        .transition_with_drop(
            Some(&automatic),
            "run-2",
            ReflectionOutcome::NoChanges,
            None,
            true,
            "2026-09-15T06:01:00.000Z",
        )
        .unwrap();
    assert_eq!(kept.state, before);
    assert_eq!(file.read().unwrap(), before);
    let cleared = file
        .transition_with_drop(
            Some(&automatic),
            "run-3",
            ReflectionOutcome::NoChanges,
            None,
            false,
            "2026-09-15T06:02:00.000Z",
        )
        .unwrap();
    assert_eq!(cleared.state, ReflectionParkState::default());
    assert!(!root.path().join(PARK_FILENAME).exists());
}

#[test]
fn filesystem_errors_are_not_treated_as_corrupt_state() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(PARK_FILENAME)).unwrap();
    let file = ReflectionParkFile::new(root.path());
    assert!(file.read().is_err());
    assert!(matches!(
        read_reflection_park_file(root.path()),
        Err(ReflectionParkFileError::Io(_))
    ));
}

#[test]
fn removing_an_absent_park_file_is_idempotent() {
    let root = tempfile::tempdir().unwrap();
    super::unlink_if_present(&root.path().join("missing")).unwrap();
}

#[test]
fn failed_atomic_publish_does_not_leave_a_temporary_file() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(PARK_FILENAME)).unwrap();
    let file = ReflectionParkFile::new(root.path());
    let state = crate::reflection::park::apply_reflection_park_failure(
        &ReflectionParkState::default(),
        "run-1",
        "2026-09-15T06:00:00.000Z",
        &deterministic_failure(),
    );

    assert!(file.write(&state).is_err());

    let entries: Vec<_> = std::fs::read_dir(root.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, vec![std::ffi::OsString::from(PARK_FILENAME)]);
}

#[cfg(unix)]
#[test]
fn park_file_is_created_with_owner_only_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let file = ReflectionParkFile::new(root.path());
    file.transition(
        Some(&run(ReflectionTrigger::StepCount)),
        "run-1",
        ReflectionOutcome::Failed,
        Some(&deterministic_failure()),
        "2026-09-15T06:00:00.000Z",
    )
    .unwrap();
    let mode = std::fs::metadata(root.path().join(PARK_FILENAME))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}
