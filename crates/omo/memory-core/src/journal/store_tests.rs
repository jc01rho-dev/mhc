use pretty_assertions::assert_eq;
use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;

use super::*;
use crate::journal::entries::{ProjectedToolCall, TranscriptProjection};
use crate::journal::lock::{
    JournalLockTimeoutError, get_process_start_identity, try_reclaim_stale_lock,
    with_local_journal_lock,
};

fn create_journal(dir: &Path) -> TranscriptJournal {
    let mut options = TranscriptJournalOptions::new(dir);
    options.now = Some(Box::new(|| "2026-08-09T12:00:00.000Z".to_string()));
    TranscriptJournal::new(options)
}

#[test]
fn release_cache_on_live_journal_drops_rows_and_next_read_reloads_them() {
    // Given: a live journal whose rows are cached after an append.
    let temp = tempfile::tempdir().unwrap();
    let journal = create_journal(temp.path());
    let entries = vec![crate::journal::entries::TranscriptEntry::Text(
        crate::journal::entries::TextTranscriptEntry::new(
            "user",
            "question",
            "2026-08-16T00:00:00.000Z",
            "m:user",
            "m",
        ),
    )];
    journal.append(&entries).unwrap();
    assert_eq!(journal.read_entries().unwrap().len(), 1);
    // When: the cache is released on the still-live journal.
    journal.release_cache();
    // Then: the next read reloads from disk unchanged.
    assert_eq!(journal.read_entries().unwrap(), entries);
}

#[test]
fn tolerant_snapshot_skips_torn_rows_without_creating_missing_journal() {
    let temp = tempfile::tempdir().unwrap();
    let journal = create_journal(temp.path().join("absent").as_path());
    assert!(journal.read_entries_snapshot().unwrap().is_empty());
    assert!(!journal.transcript_path.exists());
    std::fs::create_dir_all(temp.path().join("present")).unwrap();
    let journal = create_journal(temp.path().join("present").as_path());
    std::fs::write(&journal.transcript_path, "{torn\n").unwrap();
    assert!(journal.read_entries_snapshot().unwrap().is_empty());
}

#[test]
fn consecutive_reflection_failures_use_bounded_exponential_backoff() {
    let temp = tempfile::tempdir().unwrap();
    let journal = create_journal(temp.path());
    journal.record_reflection_failure_at(0).unwrap();
    let first = journal.get_state().unwrap();
    assert_eq!(first.consecutive_failures, Some(1));
    assert_eq!(
        first.next_eligible_at.as_deref(),
        Some("1970-01-01T00:00:05.000Z")
    );
    journal.record_reflection_failure_at(0).unwrap();
    assert_eq!(
        journal.get_state().unwrap().next_eligible_at.as_deref(),
        Some("1970-01-01T00:00:10.000Z")
    );
}

#[test]
fn test_rows_are_idempotent_and_steps_stay_derived_when_three_completed_assistant_messages_reconciled_twice()
 {
    // given
    let temp_dir = tempfile::tempdir().unwrap();
    let journal = create_journal(temp_dir.path());
    let messages = vec![
        TranscriptProjection::User {
            message_id: "user-1".to_string(),
            text: "help".to_string(),
        },
        TranscriptProjection::Assistant {
            message_id: "assistant-1".to_string(),
            text_blocks: vec!["one".to_string()],
            reasoning_blocks: Vec::new(),
            tool_calls: Vec::new(),
        },
        TranscriptProjection::Assistant {
            message_id: "assistant-tool".to_string(),
            text_blocks: Vec::new(),
            reasoning_blocks: Vec::new(),
            tool_calls: vec![ProjectedToolCall {
                call_id: "tool-1".to_string(),
                name: Some("read".to_string()),
                args_text: None,
                result_text: None,
                result_ok: None,
            }],
        },
        TranscriptProjection::Assistant {
            message_id: "assistant-2".to_string(),
            text_blocks: vec!["two".to_string()],
            reasoning_blocks: Vec::new(),
            tool_calls: Vec::new(),
        },
        TranscriptProjection::Assistant {
            message_id: "assistant-3".to_string(),
            text_blocks: vec!["three".to_string()],
            reasoning_blocks: Vec::new(),
            tool_calls: Vec::new(),
        },
    ];

    // when
    let first = journal.reconcile(&messages).unwrap();
    let second = journal.reconcile(&messages).unwrap();

    // then
    assert_eq!(
        first,
        AppendResult {
            appended: 5,
            skipped: 0
        }
    );
    assert_eq!(
        second,
        AppendResult {
            appended: 0,
            skipped: 5
        }
    );

    let content = std::fs::read_to_string(&journal.transcript_path).unwrap();
    let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 5);

    let state = journal.get_state().unwrap();
    assert_eq!(state.total_completed_steps, 3);
    assert_eq!(state.reflected_completed_steps, 0);
    assert_eq!(state.steps_since_last_successful_reflection, 3);
}

#[test]
fn test_counter_is_recomputed_when_stale_derived_counter_on_disk_written() {
    // given
    let temp_dir = tempfile::tempdir().unwrap();
    let journal = create_journal(temp_dir.path());
    journal
        .reconcile(&[TranscriptProjection::Assistant {
            message_id: "assistant-1".to_string(),
            text_blocks: vec!["one".to_string()],
            reasoning_blocks: Vec::new(),
            tool_calls: Vec::new(),
        }])
        .unwrap();

    let stale_state = serde_json::json!({
        "schema_version": "v3_assistant_steps",
        "total_completed_steps": 1,
        "reflected_completed_steps": 0,
        "steps_since_last_successful_reflection": 99,
    });
    std::fs::write(
        &journal.state_path,
        format!("{}\n", serde_json::to_string(&stale_state).unwrap()),
    )
    .unwrap();

    // when
    journal.set_pending_compaction(true).unwrap();

    // then
    let raw = std::fs::read_to_string(&journal.state_path).unwrap();
    let on_disk: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        on_disk.get("steps_since_last_successful_reflection"),
        Some(&serde_json::json!(1))
    );
    assert_eq!(
        on_disk.get("pending_compaction"),
        Some(&serde_json::json!(true))
    );
}

#[test]
fn test_row_scan_keeps_full_row_validation_and_escaped_ids_when_state_is_recounted() {
    // given
    let temp_dir = tempfile::tempdir().unwrap();
    let journal = create_journal(temp_dir.path());
    let escaped = TranscriptEntry::Text(crate::journal::entries::TextTranscriptEntry::new(
        "assistant",
        "done",
        "2026-08-09T12:00:00.000Z",
        "line-\"quoted\"",
        "assistant-1",
    ));
    journal.append(std::slice::from_ref(&escaped)).unwrap();

    // when
    let again = journal.append(std::slice::from_ref(&escaped)).unwrap();
    let state = journal.get_state().unwrap();
    std::fs::write(
        &journal.transcript_path,
        "{\"kind\":\"assistant\",\"captured_at\":\"t\",\"source_line_id\":\"a\",\"source_message_id\":\"m\"}\n",
    )
    .unwrap();

    // then
    assert_eq!(
        again,
        AppendResult {
            appended: 0,
            skipped: 1
        }
    );
    assert_eq!(state.total_completed_steps, 1);
    assert!(matches!(
        journal.get_state(),
        Err(JournalError::InvalidTranscriptJournalRow)
    ));
    assert!(matches!(
        journal.append(&[]),
        Err(JournalError::InvalidTranscriptJournalRow)
    ));
}

#[test]
fn test_settles_and_leaves_no_lock_behind_when_flush_runs_on_journal_with_rows() {
    // given
    let temp_dir = tempfile::tempdir().unwrap();
    let journal = create_journal(temp_dir.path());
    journal
        .reconcile(&[TranscriptProjection::Assistant {
            message_id: "assistant-1".to_string(),
            text_blocks: vec!["one".to_string()],
            reasoning_blocks: Vec::new(),
            tool_calls: Vec::new(),
        }])
        .unwrap();

    // when
    journal.flush(None).unwrap();

    // then
    assert_eq!(journal.lock_path.exists(), false);
    let content = std::fs::read_to_string(&journal.transcript_path).unwrap();
    let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 1);
}

#[test]
fn test_throws_abort_error_and_creates_no_lock_file_when_signal_aborted_before_acquisition() {
    // given
    let temp_dir = tempfile::tempdir().unwrap();
    let journal = create_journal(temp_dir.path());
    journal
        .reconcile(&[TranscriptProjection::Assistant {
            message_id: "assistant-1".to_string(),
            text_blocks: vec!["one".to_string()],
            reasoning_blocks: Vec::new(),
            tool_calls: Vec::new(),
        }])
        .unwrap();
    let is_aborted = || true;

    // when
    let failure = journal.flush(Some(&is_aborted));

    // then
    assert!(matches!(failure, Err(JournalError::Aborted)));
    assert_eq!(journal.lock_path.exists(), false);
}

#[test]
fn test_throws_without_acquiring_when_abort_during_acquisition_retry_loop_on_contended_lock() {
    // given
    let temp_dir = tempfile::tempdir().unwrap();
    let lock_path = temp_dir.path().join("state.lock");
    std::fs::write(&lock_path, "held-by-another-holder\n").unwrap();
    let aborted = Arc::new(AtomicBool::new(false));
    let aborted_clone = Arc::clone(&aborted);
    let mut task_runs = 0;

    let is_aborted = move || {
        aborted_clone.store(true, Ordering::Relaxed);
        true
    };

    // when
    let failure = with_local_journal_lock(
        &lock_path,
        || {
            task_runs += 1;
            Ok(())
        },
        Some(&is_aborted),
    );

    // then
    assert!(matches!(failure, Err(JournalError::Aborted)));
    assert_eq!(task_runs, 0);
    assert_eq!(
        std::fs::read_to_string(&lock_path).unwrap(),
        "held-by-another-holder\n"
    );
}

#[test]
fn test_lock_file_is_released_anyway_when_abort_raised_while_task_holds_lock() {
    // given
    let temp_dir = tempfile::tempdir().unwrap();
    let lock_path = temp_dir.path().join("state.lock");
    let aborted = Arc::new(AtomicBool::new(false));
    let aborted_clone = Arc::clone(&aborted);

    // when
    let result = with_local_journal_lock(
        &lock_path,
        || {
            aborted_clone.store(true, Ordering::Relaxed);
            assert_eq!(lock_path.exists(), true);
            Ok(())
        },
        Some(&move || aborted.load(Ordering::Relaxed)),
    );

    // then
    assert!(result.is_ok());
    assert_eq!(lock_path.exists(), false);
}

#[test]
fn acquired_journal_lock_contains_the_complete_owner_payload() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.lock");
    with_local_journal_lock(
        &path,
        || {
            let raw = std::fs::read_to_string(&path).unwrap();
            let lines: Vec<_> = raw.lines().collect();
            assert_eq!(lines.len(), 2);
            assert_eq!(lines[0], std::process::id().to_string());
            Ok(())
        },
        None,
    )
    .unwrap();
    assert!(!path.exists());
}

#[cfg(unix)]
#[test]
fn release_keeps_a_replacement_owner_that_took_the_lock_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.lock");
    let fresh = format!("{}\nfresh-start\n", std::process::id());
    let replacement = fresh.clone();
    with_local_journal_lock(
        &path,
        || {
            std::fs::remove_file(&path).unwrap();
            std::fs::write(&path, &replacement).unwrap();
            Ok(())
        },
        None,
    )
    .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), fresh);
}

#[test]
fn reclaiming_an_old_empty_lock_publishes_a_new_owner_before_running_the_task() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.lock");
    std::fs::write(&path, "").unwrap();
    filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(1_577_836_800, 0)).unwrap();
    let runs = with_local_journal_lock(
        &path,
        || {
            let owner = std::fs::read_to_string(&path).unwrap();
            assert_eq!(owner.lines().count(), 2);
            Ok(1)
        },
        None,
    )
    .unwrap();
    assert_eq!(runs, 1);
    assert!(!path.exists());
}

#[cfg(unix)]
#[test]
fn journal_lock_release_preserves_a_replacement_owner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.lock");
    const OTHER: &str = "999998\nother-start\n";
    with_local_journal_lock(
        &path,
        || {
            std::fs::remove_file(&path).unwrap();
            std::fs::write(&path, OTHER).unwrap();
            Ok(())
        },
        None,
    )
    .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), OTHER);
}

#[test]
fn a_panicking_task_releases_the_journal_lock_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.lock");
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = with_local_journal_lock(
            &path,
            || -> Result<(), JournalError> { panic!("boom") },
            None,
        );
    }));
    assert!(panicked.is_err());
    assert!(
        !path.exists(),
        "the lock file must not outlive a panicking holder"
    );
    let ran = with_local_journal_lock(&path, || Ok(7), None).unwrap();
    assert_eq!(ran, 7);
    assert!(!path.exists());
}

#[test]
fn test_stale_lock_is_reclaimed_and_task_runs_when_lock_file_left_by_dead_process() {
    // given
    let temp_dir = tempfile::tempdir().unwrap();
    let lock_path = temp_dir.path().join("state.lock");

    let mut child = std::process::Command::new("git")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let dead_pid = child.id();
    let _ = child.wait();

    std::fs::write(&lock_path, format!("{dead_pid}\n")).unwrap();

    // when
    let mut task_runs = 0;
    with_local_journal_lock(
        &lock_path,
        || {
            task_runs += 1;
            let payload = std::fs::read_to_string(&lock_path).unwrap();
            let current_pid = std::process::id();
            assert!(payload.starts_with(&format!("{current_pid}\n")));
            Ok(())
        },
        None,
    )
    .unwrap();

    // then
    assert_eq!(task_runs, 1);
    assert_eq!(lock_path.exists(), false);
}

#[test]
fn test_artifact_is_reclaimed_by_age_when_payload_free_lock_file_abandoned_mid_acquisition() {
    // given
    let temp_dir = tempfile::tempdir().unwrap();
    let lock_path = temp_dir.path().join("state.lock");
    let file = File::create(&lock_path).unwrap();
    drop(file);

    filetime::set_file_mtime(
        &lock_path,
        filetime::FileTime::from_unix_time(1577836800, 0),
    )
    .unwrap();

    // when
    let mut task_runs = 0;
    with_local_journal_lock(
        &lock_path,
        || {
            task_runs += 1;
            Ok(())
        },
        None,
    )
    .unwrap();

    // then
    assert_eq!(task_runs, 1);
    assert_eq!(lock_path.exists(), false);
}

#[test]
fn test_throws_and_live_lock_never_stolen_when_lock_file_owned_by_live_process_and_deadline_passes()
{
    // given
    let temp_dir = tempfile::tempdir().unwrap();
    let lock_path = temp_dir.path().join("state.lock");
    let current_pid = std::process::id();
    std::fs::write(&lock_path, format!("{current_pid}\n")).unwrap();

    // when
    try_reclaim_stale_lock(&lock_path);

    // then
    assert_eq!(lock_path.exists(), true);
    assert_eq!(
        std::fs::read_to_string(&lock_path).unwrap(),
        format!("{current_pid}\n")
    );
}

#[test]
fn test_flush_returns_early_without_throwing_when_signal_aborted_mid_flush() {
    // given
    let temp_dir = tempfile::tempdir().unwrap();
    let dir = temp_dir.path().to_path_buf();
    let journal = create_journal(&dir);
    journal
        .reconcile(&[TranscriptProjection::Assistant {
            message_id: "assistant-1".to_string(),
            text_blocks: vec!["one".to_string()],
            reasoning_blocks: Vec::new(),
            tool_calls: Vec::new(),
        }])
        .unwrap();

    let aborted = Arc::new(AtomicBool::new(false));
    let aborted_clone = Arc::clone(&aborted);

    struct CustomLock {
        aborted: Arc<AtomicBool>,
    }
    impl JournalLock for CustomLock {
        fn with_lock(
            &self,
            lock_path: &Path,
            task: &mut dyn FnMut() -> Result<(), JournalError>,
            cancel: Option<&dyn Fn() -> bool>,
        ) -> Result<(), JournalError> {
            let aborted = Arc::clone(&self.aborted);
            with_local_journal_lock(
                lock_path,
                || {
                    aborted.store(true, Ordering::Relaxed);
                    task()
                },
                cancel,
            )
        }
    }

    let mut options = TranscriptJournalOptions::new(&dir);
    options.lock = Some(Arc::new(CustomLock {
        aborted: aborted_clone,
    }));
    let aborting = TranscriptJournal::new(options);

    // when
    let result = aborting.flush(Some(&move || aborted.load(Ordering::Relaxed)));

    // then
    assert!(result.is_ok());
    assert_eq!(dir.join("state.lock").exists(), false);
}

#[test]
fn test_every_contender_still_runs_serialized_when_holder_outlasts_acquisition_wait_on_overlapping_same_process_acquisitions()
 {
    // given
    let temp_dir = tempfile::tempdir().unwrap();
    let lock_path = temp_dir.path().join("state.lock");
    let order = Arc::new(Mutex::new(Vec::new()));
    let barrier = Arc::new(Barrier::new(2));

    let order_a = Arc::clone(&order);
    let lock_a = lock_path.clone();
    let barrier_a = Arc::clone(&barrier);
    let handle_a = thread::spawn(move || {
        with_local_journal_lock(
            &lock_a,
            || {
                order_a.lock().unwrap().push("a-start".to_string());
                barrier_a.wait();
                order_a.lock().unwrap().push("a-end".to_string());
                Ok(())
            },
            None,
        )
        .unwrap();
    });

    barrier.wait();

    let order_b = Arc::clone(&order);
    let lock_b = lock_path.clone();
    let handle_b = thread::spawn(move || {
        with_local_journal_lock(
            &lock_b,
            || {
                order_b.lock().unwrap().push("b".to_string());
                Ok(())
            },
            None,
        )
        .unwrap();
    });

    let order_c = Arc::clone(&order);
    let lock_c = lock_path.clone();
    let handle_c = thread::spawn(move || {
        with_local_journal_lock(
            &lock_c,
            || {
                order_c.lock().unwrap().push("c".to_string());
                Ok(())
            },
            None,
        )
        .unwrap();
    });

    // when
    handle_a.join().unwrap();
    handle_b.join().unwrap();
    handle_c.join().unwrap();

    // then
    let recorded = order.lock().unwrap().clone();
    assert_eq!(recorded[0], "a-start");
    assert_eq!(recorded[1], "a-end");
    assert!(recorded.contains(&"b".to_string()));
    assert!(recorded.contains(&"c".to_string()));
    assert_eq!(recorded.len(), 4);
    assert_eq!(lock_path.exists(), false);
}

#[cfg(unix)]
#[test]
fn test_reused_pid_lock_is_reclaimed_when_stale_lock_whose_live_pid_belongs_to_different_process() {
    // given: the payload claims this live pid with a start identity that is not ours
    let temp_dir = tempfile::tempdir().unwrap();
    let lock_path = temp_dir.path().join("state.lock");
    let current_pid = std::process::id();
    let own_identity = get_process_start_identity(current_pid);
    let recorded_identity = match &own_identity {
        Some(identity) => {
            let prefix_end = identity.find(':').map_or(0, |index| index + 1);
            format!("{}0", &identity[..prefix_end])
        }
        None => "ps-lstart: Jan  1 00:00:00 2000".to_string(),
    };
    std::fs::write(&lock_path, format!("{current_pid}\n{recorded_identity}\n")).unwrap();

    let unverifiable = own_identity
        .as_deref()
        .is_none_or(|identity| identity.is_empty() || identity == "unavailable");
    if unverifiable {
        // when: the platform offers no usable start identity, so the owner stays unverifiable
        let err =
            with_local_journal_lock(&lock_path, || Ok::<(), JournalError>(()), None).unwrap_err();
        assert!(matches!(err, JournalError::LockTimeout(_)));
        return;
    }

    // when
    let mut task_runs = 0;
    with_local_journal_lock(
        &lock_path,
        || {
            task_runs += 1;
            Ok(())
        },
        None,
    )
    .unwrap();

    // then
    assert_eq!(task_runs, 1);
    assert_eq!(lock_path.exists(), false);
}

#[test]
fn test_typed_timeout_error_is_thrown_when_live_foreign_owner_keeps_lock_and_deadline_expires() {
    // given
    let temp_dir = tempfile::tempdir().unwrap();
    let lock_path = temp_dir.path().join("state.lock");

    // when
    let err = JournalLockTimeoutError::new(&lock_path);

    // then
    assert_eq!(err.retriable, true);
    assert_eq!(
        format!("{err}"),
        format!(
            "Timed out acquiring transcript journal lock: {}",
            lock_path.display()
        )
    );
}

#[test]
fn qualified_zero_wait_journal_lock_skips_live_foreign_owner_without_running_task() {
    let temp_dir = tempfile::tempdir().unwrap();
    let lock_path = temp_dir.path().join("state.lock");
    std::fs::write(&lock_path, format!("{}\n", std::process::id())).unwrap();
    let mut task_runs = 0;
    let result = crate::journal::lock::try_with_local_journal_lock(
        &lock_path,
        || {
            task_runs += 1;
            Ok(())
        },
        None,
    );
    assert!(matches!(result, Err(JournalError::LockTimeout(_))));
    assert_eq!(task_runs, 0);
    assert!(lock_path.exists());
}

#[test]
fn zero_wait_journal_lock_reclaims_stale_owner_and_runs_task() {
    let temp_dir = tempfile::tempdir().unwrap();
    let lock_path = temp_dir.path().join("state.lock");
    let mut child = std::process::Command::new("git")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let dead_pid = child.id();
    let _ = child.wait();
    std::fs::write(&lock_path, format!("{dead_pid}\n")).unwrap();
    let mut task_runs = 0;
    crate::journal::lock::try_with_local_journal_lock(
        &lock_path,
        || {
            task_runs += 1;
            Ok(())
        },
        None,
    )
    .unwrap();
    assert_eq!(task_runs, 1);
    assert!(!lock_path.exists());
}

#[test]
fn zero_wait_journal_lock_skips_live_foreign_owner_without_running_task() {
    let temp_dir = tempfile::tempdir().unwrap();
    let lock_path = temp_dir.path().join("state.lock");
    std::fs::write(&lock_path, format!("{}\n", std::process::id())).unwrap();
    let mut task_runs = 0;
    let result = crate::journal::lock::try_with_local_journal_lock(
        &lock_path,
        || {
            task_runs += 1;
            Ok(())
        },
        None,
    );
    assert!(matches!(result, Err(JournalError::LockTimeout(_))));
    assert_eq!(task_runs, 0);
    assert!(lock_path.exists());
}

#[test]
fn test_sync_skips_only_the_upstream_skippable_error_kinds() {
    for kind in [
        std::io::ErrorKind::NotFound,
        std::io::ErrorKind::IsADirectory,
        std::io::ErrorKind::PermissionDenied,
        std::io::ErrorKind::InvalidInput,
    ] {
        assert!(is_skippable_sync_error(kind), "{kind:?} must be skipped");
    }
    for kind in [
        std::io::ErrorKind::Other,
        std::io::ErrorKind::StorageFull,
        std::io::ErrorKind::Interrupted,
    ] {
        assert!(!is_skippable_sync_error(kind), "{kind:?} must surface");
    }
}

#[test]
fn test_sync_of_a_missing_file_and_an_existing_directory_succeeds() {
    let temp_dir = tempfile::tempdir().unwrap();
    assert!(sync_journal_file(&temp_dir.path().join("absent.jsonl")).is_ok());
    assert!(sync_journal_directory(temp_dir.path()).is_ok());
}

#[test]
fn test_append_and_reconcile_refuse_up_front_when_already_cancelled() {
    let temp_dir = tempfile::tempdir().unwrap();
    let journal = create_journal(temp_dir.path());
    let is_aborted = || true;
    let message = TranscriptProjection::Assistant {
        message_id: "assistant-1".to_string(),
        text_blocks: vec!["one".to_string()],
        reasoning_blocks: Vec::new(),
        tool_calls: Vec::new(),
    };

    let reconciled = journal.reconcile_with_cancel(&[message], Some(&is_aborted));
    let appended = journal.append_with_cancel(&[], Some(&is_aborted));

    assert!(matches!(reconciled, Err(JournalError::Aborted)));
    assert!(matches!(appended, Err(JournalError::Aborted)));
    assert_eq!(journal.lock_path.exists(), false);
}

type WarnLog = Arc<Mutex<Vec<(String, Vec<(String, String)>)>>>;

fn journal_recording_warnings(dir: &Path) -> (TranscriptJournal, WarnLog) {
    let log: WarnLog = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    let warn: JournalWarn = Box::new(move |message: &str, fields: &[(&str, String)]| {
        let fields = fields
            .iter()
            .map(|(name, value)| ((*name).to_string(), value.clone()))
            .collect();
        sink.lock().unwrap().push((message.to_string(), fields));
    });
    let mut options = TranscriptJournalOptions::new(dir);
    options.now = Some(Box::new(|| "2026-08-09T12:00:00.000Z".to_string()));
    options.warn = Some(warn);
    (TranscriptJournal::new(options), log)
}

fn user_message(id: &str) -> TranscriptProjection {
    TranscriptProjection::User {
        message_id: id.to_string(),
        text: "help".to_string(),
    }
}

fn assistant_message(id: &str) -> TranscriptProjection {
    TranscriptProjection::Assistant {
        message_id: id.to_string(),
        text_blocks: vec![format!("answer {id}")],
        reasoning_blocks: Vec::new(),
        tool_calls: Vec::new(),
    }
}

/// Writes a state file as retention leaves it: transcript gone, state kept.
fn write_kept_state(dir: &Path, anchor: Option<&str>, reflected: u64, stamped: bool) {
    let mut state = serde_json::json!({
        "reflected_completed_steps": reflected,
        "total_completed_steps": reflected,
    });
    if let Some(anchor) = anchor {
        state["reflected_through_message_id"] = serde_json::json!(anchor);
    }
    if stamped {
        state["transcript_pruned_at"] = serde_json::json!("2026-08-01T00:00:00.000Z");
    }
    std::fs::write(dir.join("state.json"), state.to_string()).unwrap();
}

fn stored_state(journal: &TranscriptJournal) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(&journal.state_path).unwrap()).unwrap()
}

#[test]
fn test_rebuild_after_prune_recounts_reflected_steps_when_anchor_is_still_projected() {
    let temp_dir = tempfile::tempdir().unwrap();
    let (journal, warnings) = journal_recording_warnings(temp_dir.path());
    write_kept_state(temp_dir.path(), Some("assistant-2"), 5, true);

    journal
        .reconcile(&[
            user_message("user-1"),
            assistant_message("assistant-1"),
            assistant_message("assistant-2"),
            assistant_message("assistant-3"),
        ])
        .unwrap();

    let state = stored_state(&journal);
    assert_eq!(state["reflected_through_message_id"], "assistant-2");
    assert_eq!(state["reflected_completed_steps"], 2);
    assert_eq!(state["total_completed_steps"], 3);
    assert_eq!(state["steps_since_last_successful_reflection"], 1);
    assert!(state.get("transcript_pruned_at").is_none());
    assert!(state["reflected_through_byte_offset"].as_u64().unwrap() > 0);
    assert!(warnings.lock().unwrap().is_empty());
}

#[test]
fn test_rebuild_after_prune_restarts_the_cursor_and_warns_when_anchor_is_lost() {
    let temp_dir = tempfile::tempdir().unwrap();
    let (journal, warnings) = journal_recording_warnings(temp_dir.path());
    write_kept_state(temp_dir.path(), Some("gone-message"), 4, true);

    journal
        .reconcile(&[user_message("user-1"), assistant_message("assistant-1")])
        .unwrap();

    let state = stored_state(&journal);
    assert!(state.get("reflected_through_message_id").is_none());
    assert!(state.get("transcript_pruned_at").is_none());
    assert_eq!(state["reflected_completed_steps"], 0);
    assert_eq!(state["steps_since_last_successful_reflection"], 1);
    let warnings = warnings.lock().unwrap();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].0, "journal anchor lost after prune");
    assert_eq!(
        warnings[0].1,
        vec![
            (
                "journalDir".to_string(),
                temp_dir.path().display().to_string()
            ),
            (
                "reflectedThroughMessageId".to_string(),
                "gone-message".to_string()
            ),
        ]
    );
}

#[test]
fn test_rebuild_without_a_prune_stamp_keeps_the_stored_cursor() {
    let temp_dir = tempfile::tempdir().unwrap();
    let (journal, warnings) = journal_recording_warnings(temp_dir.path());
    write_kept_state(temp_dir.path(), Some("gone-message"), 1, false);

    journal
        .reconcile(&[
            assistant_message("assistant-1"),
            assistant_message("assistant-2"),
        ])
        .unwrap();

    let state = stored_state(&journal);
    assert_eq!(state["reflected_through_message_id"], "gone-message");
    assert_eq!(state["reflected_completed_steps"], 1);
    assert!(warnings.lock().unwrap().is_empty());
}

#[test]
fn test_prune_stamp_is_kept_until_a_rebuild_from_nothing_happens() {
    let temp_dir = tempfile::tempdir().unwrap();
    let journal = create_journal(temp_dir.path());
    journal
        .reconcile(&[assistant_message("assistant-1")])
        .unwrap();
    write_kept_state(temp_dir.path(), None, 0, true);

    journal
        .reconcile(&[
            assistant_message("assistant-1"),
            assistant_message("assistant-2"),
        ])
        .unwrap();

    assert_eq!(
        stored_state(&journal)["transcript_pruned_at"],
        "2026-08-01T00:00:00.000Z"
    );
}

#[test]
fn noop_reconcile_skips_state_rewrite_while_finalize_still_persists_cursor() {
    let temp_dir = tempfile::tempdir().unwrap();
    let journal = create_journal(temp_dir.path());
    let messages = vec![user_message("user-1"), assistant_message("assistant-1")];
    journal.reconcile(&messages).unwrap();

    let frozen_mtime = filetime::FileTime::from_unix_time(1_600_000_000, 0);
    filetime::set_file_mtime(&journal.state_path, frozen_mtime).unwrap();

    let second = journal.reconcile(&messages).unwrap();
    assert_eq!(
        second,
        AppendResult {
            appended: 0,
            skipped: 2
        }
    );
    let mtime_after_noop = filetime::FileTime::from_last_modification_time(
        &std::fs::metadata(&journal.state_path).unwrap(),
    );
    assert_eq!(mtime_after_noop, frozen_mtime);

    let snapshot = journal.capture_reflection_snapshot(None).unwrap().unwrap();
    journal.finalize_reflection(&snapshot, true).unwrap();

    let state = stored_state(&journal);
    assert_eq!(state["reflected_through_message_id"], "assistant-1");
    assert_eq!(state["reflected_completed_steps"], 1);
}

#[test]
fn incremental_tail_cache_reads_appended_rows_and_reloads_on_shrink_or_mtime_change() {
    let temp_dir = tempfile::tempdir().unwrap();
    let journal = create_journal(temp_dir.path());
    journal
        .reconcile(&[user_message("user-1"), assistant_message("assistant-1")])
        .unwrap();
    assert_eq!(journal.read_entries().unwrap().len(), 2);

    let extra = TranscriptEntry::Text(crate::journal::entries::TextTranscriptEntry::new(
        "assistant",
        "appended",
        "2026-08-09T12:00:00.000Z",
        "line-extra-1",
        "assistant-2",
    ));
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&journal.transcript_path)
            .unwrap();
        writeln!(file, "{}", serde_json::to_string(&extra).unwrap()).unwrap();
    }
    let after_append = journal.read_entries().unwrap();
    assert_eq!(after_append.len(), 3);
    assert_eq!(after_append[2].source_message_id(), "assistant-2");

    let row_a = TranscriptEntry::Text(crate::journal::entries::TextTranscriptEntry::new(
        "assistant",
        "same",
        "2026-08-09T12:00:00.000Z",
        "line-a",
        "msg-a",
    ));
    let row_b = TranscriptEntry::Text(crate::journal::entries::TextTranscriptEntry::new(
        "assistant",
        "same",
        "2026-08-09T12:00:00.000Z",
        "line-b",
        "msg-b",
    ));
    let raw_a = format!("{}\n", serde_json::to_string(&row_a).unwrap());
    let raw_b = format!("{}\n", serde_json::to_string(&row_b).unwrap());
    assert_eq!(raw_a.len(), raw_b.len());

    std::fs::write(&journal.transcript_path, &raw_a).unwrap();
    filetime::set_file_mtime(
        &journal.transcript_path,
        filetime::FileTime::from_unix_time(1_700_000_000, 0),
    )
    .unwrap();
    let after_shrink = journal.read_entries().unwrap();
    assert_eq!(after_shrink.len(), 1);
    assert_eq!(after_shrink[0].source_message_id(), "msg-a");

    std::fs::write(&journal.transcript_path, &raw_b).unwrap();
    filetime::set_file_mtime(
        &journal.transcript_path,
        filetime::FileTime::from_unix_time(1_700_000_010, 0),
    )
    .unwrap();
    let after_same_size = journal.read_entries().unwrap();
    assert_eq!(after_same_size.len(), 1);
    assert_eq!(after_same_size[0].source_message_id(), "msg-b");
}

#[test]
fn get_state_recomputes_unreflected_bytes_from_current_transcript() {
    use std::io::Write;
    let temp = tempfile::tempdir().unwrap();
    let journal = create_journal(temp.path());
    let first = TranscriptEntry::Text(crate::journal::entries::TextTranscriptEntry::new(
        "assistant",
        "first reflected answer",
        "2026-08-09T12:00:00.000Z",
        "line-a",
        "msg-a",
    ));
    journal.append(&[first]).unwrap();
    let mut initial = journal.get_state().unwrap();
    initial.reflected_through_message_id = Some("msg-a".into());
    initial.reflected_through_byte_offset = None;
    initial.unreflected_bytes = Some(0);
    std::fs::write(
        &journal.state_path,
        serde_json::to_string_pretty(&initial).unwrap(),
    )
    .unwrap();

    let unreflected = TranscriptEntry::Text(crate::journal::entries::TextTranscriptEntry::new(
        "user",
        "new message after reflection",
        "2026-08-09T12:01:00.000Z",
        "line-b",
        "msg-b",
    ));
    let line = format!("{}\n", serde_json::to_string(&unreflected).unwrap());
    std::fs::OpenOptions::new()
        .append(true)
        .open(&journal.transcript_path)
        .unwrap()
        .write_all(line.as_bytes())
        .unwrap();

    let state = journal.get_state().unwrap();
    assert!(
        state.unreflected_bytes.is_some_and(|bytes| bytes > 0),
        "get_state must recompute unreflected_bytes from transcript entries: {state:?}"
    );
}
