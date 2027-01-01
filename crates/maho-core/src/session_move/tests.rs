//! Regression cases ported from the session-move suite, including every durable boundary.
use super::*;
use bundle::{MoveManifest, RepositoryIdentity};
use landing_occupied::LandingFile;
use move_ledger::{MoveLedger, MoveRecord, MoveStatus};
use move_steps::{MoveStep, with_move_step_hook};
use serde_json::json;
use std::path::{Path, PathBuf};
fn identity(_: &Path) -> Result<Option<RepositoryIdentity>, String> {
    Ok(Some(RepositoryIdentity {
        root_commits: vec!["a".repeat(40)],
        origin_url: None,
    }))
}
struct Fixture {
    _root: tempfile::TempDir,
    sender: PathBuf,
    bundle: PathBuf,
    receiver: PathBuf,
    ledger: MoveLedger,
}
impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let sender = root.path().join("sender/session.jsonl");
        std::fs::create_dir_all(sender.parent().expect("parent")).expect("sender dir");
        std::fs::write(
            &sender,
            format!("{}\n", json!({"type":"session","id":"s1","cwd":"/old"})),
        )
        .expect("session");
        append_custom(
            &sender,
            "repository-identity",
            json!({"rootCommits":["a".repeat(40)]}),
        )
        .await
        .expect("identity");
        let bundle = root.path().join("bundle");
        let receiver = root.path().join("receiver");
        let ledger = MoveLedger::new(root.path().join("ledger"));
        let fixture = Self {
            _root: root,
            sender,
            bundle,
            receiver,
            ledger,
        };
        fixture.export(None).await.expect("export");
        fixture.ledger.prepare("m1").await.expect("ready");
        fixture
    }
    async fn export(&self, state: Option<&Path>) -> Result<MoveManifest, String> {
        export::export_session_for_move(export::ExportSessionForMoveOptions {
            session_file: &self.sender,
            move_id: "m1",
            target: "receiver",
            dropped_user_messages: &["hello".into()],
            bundle_dir: &self.bundle,
            extension_state_dir: state,
            resolve_extension_state: None,
            guard: None,
            locked_guard: None,
        })
        .await
    }
    async fn import(&self) -> Result<PathBuf, String> {
        import::import_moved_session(import::ImportMovedSessionOptions {
            bundle_dir: &self.bundle,
            target_cwd: &self.receiver,
            ledger: &self.ledger,
            session_dir: Some(&self.receiver),
            sessions_root: None,
            from: Some("sender"),
            read_identity: Some(&identity),
        })
        .await
    }
    async fn finish(&self, answer: &MoveStatus) -> Result<finish::FinishOutcome, String> {
        finish::finish_move(finish::FinishMoveOptions {
            session_file: &self.sender,
            bundle_dir: &self.bundle,
            move_id: "m1",
            answer,
            guard: None,
        })
        .await
    }
    async fn revoke(&self, file: &Path) -> Result<(), String> {
        revoke::revoke_imported_move(revoke::RevokeMoveOptions {
            session_file: file,
            move_id: "m1",
            ledger: &self.ledger,
            guard: None,
        })
        .await
    }
}
async fn export_of_session_in(cwd: &Path) -> MoveManifest {
    let root = tempfile::tempdir().expect("tempdir");
    let session = root.path().join("sender/session.jsonl");
    std::fs::create_dir_all(session.parent().expect("parent")).expect("sender dir");
    std::fs::write(
        &session,
        format!(
            "{}\n",
            json!({"type":"session","id":"s1","cwd":cwd.to_string_lossy()})
        ),
    )
    .expect("session");
    export::export_session_for_move(export::ExportSessionForMoveOptions {
        session_file: &session,
        move_id: "m1",
        target: "receiver",
        dropped_user_messages: &[],
        bundle_dir: &root.path().join("bundle"),
        extension_state_dir: None,
        resolve_extension_state: None,
        guard: None,
        locked_guard: None,
    })
    .await
    .expect("export")
}
fn git(cwd: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .expect("git");
    assert!(output.status.success(), "git {args:?} failed");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}
// 2026-11-26: a session that never recorded its repository (every session mhc starts) was refused by the import as
// move_repository_mismatch even when the target held the same repository, so no lane could be moved.
#[tokio::test]
async fn export_reads_the_repository_from_the_checkout_when_the_session_recorded_none() {
    let repo = tempfile::tempdir().expect("tempdir");
    git(repo.path(), &["init", "-q"]);
    git(
        repo.path(),
        &["commit", "-q", "--allow-empty", "-m", "root"],
    );
    let root = git(repo.path(), &["rev-list", "--max-parents=0", "HEAD"]);
    let manifest = export_of_session_in(repo.path()).await;
    assert_eq!(
        manifest.repository,
        Some(RepositoryIdentity {
            root_commits: vec![root],
            origin_url: None,
        })
    );
}
#[tokio::test]
async fn export_of_a_session_outside_any_repository_still_carries_no_identity() {
    let plain = tempfile::tempdir().expect("tempdir");
    assert_eq!(export_of_session_in(plain.path()).await.repository, None);
}
#[tokio::test]
async fn import_fault_boundaries_reconcile_from_file_and_never_land_twice() {
    for boundary in [
        MoveStep::ImportReceived,
        MoveStep::ImportStamped,
        MoveStep::ImportRenamed,
        MoveStep::ImportAccepted,
    ] {
        let f = Fixture::new().await;
        let failed = with_move_step_hook(
            std::sync::Arc::new(move |step| {
                if step == boundary {
                    Err("injected".into())
                } else {
                    Ok(())
                }
            }),
            f.import(),
        )
        .await;
        assert!(failed.is_err(), "{boundary:?}");
        let status = import::answer_move_status(&f.ledger, "m1", None)
            .await
            .expect("status");
        match boundary {
            MoveStep::ImportReceived => {
                assert_eq!(status, MoveStatus::Receiving);
                f.import().await.expect("retry");
            }
            MoveStep::ImportStamped => {
                assert!(matches!(status, MoveStatus::Failed { .. }));
                assert!(f.import().await.is_err());
            }
            _ => {
                assert_eq!(status, MoveStatus::Accepted);
                f.import().await.expect("same landed file");
            }
        }
        let other = f.receiver.join("other");
        assert!(
            import::import_moved_session(import::ImportMovedSessionOptions {
                bundle_dir: &f.bundle,
                target_cwd: &other,
                ledger: &f.ledger,
                session_dir: Some(&other),
                sessions_root: None,
                from: None,
                read_identity: Some(&identity)
            })
            .await
            .is_err()
        );
        assert_ne!(
            ownership::session_ownership(&entries(&f.sender).await),
            ownership::SessionOwnership::Writable
        );
    }
}
#[tokio::test]
async fn revoke_fault_boundaries_preserve_the_mark_and_reclaim_sender() {
    for boundary in [MoveStep::RevokeSealed, MoveStep::RevokeMarked] {
        let f = Fixture::new().await;
        let imported = f.import().await.expect("import");
        assert!(
            with_move_step_hook(
                std::sync::Arc::new(move |step| if step == boundary {
                    Err("injected".into())
                } else {
                    Ok(())
                }),
                f.revoke(&imported)
            )
            .await
            .is_err()
        );
        let answer = import::answer_move_status(&f.ledger, "m1", None)
            .await
            .expect("status");
        assert_eq!(answer, MoveStatus::AcceptedRevoked);
        f.revoke(&imported).await.expect("idempotent revoke");
        f.finish(&answer).await.expect("reclaim");
        assert_eq!(
            ownership::session_ownership(&entries(&f.sender).await),
            ownership::SessionOwnership::Writable
        );
        assert_ne!(
            ownership::session_ownership(&entries(&imported).await),
            ownership::SessionOwnership::Writable
        );
    }
}
#[tokio::test]
async fn finish_fault_boundaries_requeue_exactly_once() {
    for boundary in [MoveStep::FinishRecorded, MoveStep::FinishRequeued] {
        let f = Fixture::new().await;
        let answer = MoveStatus::Failed {
            reason: move_ledger::FailReason::ImportFailed,
        };
        assert!(
            with_move_step_hook(
                std::sync::Arc::new(move |step| if step == boundary {
                    Err("injected".into())
                } else {
                    Ok(())
                }),
                f.finish(&answer)
            )
            .await
            .is_err()
        );
        f.finish(&answer).await.expect("retry finish");
        f.finish(&answer).await.expect("repeat finish");
        assert!(!f.bundle.exists());
        assert_eq!(
            entries(&f.sender)
                .await
                .iter()
                .filter(|e| e["customType"] == "pending_input_transition"
                    && e["data"]["input"]["clientMessageId"] == "move:m1:0")
                .count(),
            1
        );
    }
}
#[tokio::test]
async fn finish_of_a_file_the_move_never_held_changes_nothing_and_says_so() {
    let f = Fixture::new().await;
    let other = f._root.path().join("other/session.jsonl");
    std::fs::create_dir_all(other.parent().expect("parent")).expect("dir");
    std::fs::write(
        &other,
        format!("{}\n", json!({"type":"session","id":"s2","cwd":"/old"})),
    )
    .expect("session");
    let outcome = finish::finish_move(finish::FinishMoveOptions {
        session_file: &other,
        bundle_dir: &f.bundle,
        move_id: "m1",
        answer: &MoveStatus::Accepted,
        guard: None,
    })
    .await
    .expect("finish");
    assert!(!outcome.held_this_move);
    assert!(f.bundle.exists());
    let held = f.finish(&MoveStatus::Accepted).await.expect("held finish");
    assert!(held.held_this_move);
    assert!(!f.bundle.exists());
}
#[tokio::test]
async fn finish_refuses_and_keeps_files_for_a_file_another_move_released() {
    let f = Fixture::new().await;
    let other = f._root.path().join("foreign/session.jsonl");
    std::fs::create_dir_all(other.parent().expect("parent")).expect("dir");
    std::fs::write(
        &other,
        format!("{}\n", json!({"type":"session","id":"s9","cwd":"/old"})),
    )
    .expect("session");
    append_custom(
        &other,
        ownership::SESSION_RELEASED,
        json!({"reason":"move","move_id":"m2","session_id":"s9","target":"t"}),
    )
    .await
    .expect("release for another move");
    let result = finish::finish_move(finish::FinishMoveOptions {
        session_file: &other,
        bundle_dir: &f.bundle,
        move_id: "m1",
        answer: &MoveStatus::Accepted,
        guard: None,
    })
    .await;
    assert!(result.expect_err("other move").contains("move_mismatch"));
    assert!(f.bundle.exists());
}
#[tokio::test]
async fn an_entry_without_a_session_id_does_not_count_as_held() {
    let f = Fixture::new().await;
    let legacy = f._root.path().join("legacy/session.jsonl");
    std::fs::create_dir_all(legacy.parent().expect("parent")).expect("dir");
    std::fs::write(
        &legacy,
        format!("{}\n", json!({"type":"session","id":"s7","cwd":"/old"})),
    )
    .expect("session");
    append_custom(
        &legacy,
        ownership::SESSION_RECLAIMED,
        json!({"move_id":"m1"}),
    )
    .await
    .expect("legacy entry without session id");
    let outcome = finish::finish_move(finish::FinishMoveOptions {
        session_file: &legacy,
        bundle_dir: &f.bundle,
        move_id: "m1",
        answer: &MoveStatus::Accepted,
        guard: None,
    })
    .await
    .expect("finish");
    assert!(!outcome.held_this_move);
    assert!(f.bundle.exists());
}
// 2026-12-12: an attempt that ends fenced on an already-landed move removed the whole move staging folder, so a
// concurrent attempt of the same move lost the copy it was still making and failed the move (senpi#4016). Only the
// attempt's own folder is removed, and the move's folder once it has emptied.
#[tokio::test]
async fn an_attempt_fenced_on_a_landed_move_keeps_a_concurrent_attempts_staging() {
    let f = Fixture::new().await;
    let move_folder =
        import_staging::move_staging_folder(&session_lock::real_session_path(&f.receiver), "m1");
    let sibling = move_folder.join("attempt-sibling");
    std::fs::create_dir_all(&sibling).expect("sibling attempt");
    std::fs::write(sibling.join("session.jsonl"), "still copying").expect("sibling copy");
    // The landing import's rename puts the file in place, then this attempt is fenced: the landed file answers it.
    let imported = with_move_step_hook(
        std::sync::Arc::new(|step| {
            if step == MoveStep::ImportRenamed {
                Err("move_fenced: Move m1 can no longer be imported here".to_string())
            } else {
                Ok(())
            }
        }),
        f.import(),
    )
    .await
    .expect("landed file answers");
    assert_eq!(
        import::import_outcome(&imported, "m1").await,
        move_landing::LandingOutcome::MovedIn
    );
    assert_eq!(
        import::answer_move_status(&f.ledger, "m1", None)
            .await
            .expect("status"),
        MoveStatus::Accepted
    );
    assert_eq!(
        std::fs::read_to_string(sibling.join("session.jsonl")).expect("sibling copy survives"),
        "still copying"
    );
}
#[tokio::test]
async fn payloads_are_verified_staged_and_redelivered_on_fresh_attempt_copies() {
    let f = Fixture::new().await;
    let state = f._root.path().join("state");
    std::fs::create_dir_all(state.join("probe")).expect("state");
    std::fs::write(state.join("probe/state.json"), "original").expect("write");
    let manifest = f.export(Some(&state)).await.expect("export state");
    assert_eq!(manifest.payloads[0].files[0].path, "state/probe/state.json");
    let imported = f.import().await.expect("import");
    let mut stale = PathBuf::new();
    extension_state::restore_moved_state(&imported, |event| {
        stale = event.dir.clone();
        async move {
            assert!(!event.redelivered);
            std::fs::write(event.dir.join("probe/state.json"), "mutated").expect("mutate");
            Ok(false)
        }
    })
    .await
    .expect("failed delivery");
    std::fs::create_dir_all(stale.join("probe")).expect("late attempt");
    std::fs::write(stale.join("probe/state.json"), "late").expect("late write");
    extension_state::restore_moved_state(&imported, |event| async move {
        assert!(event.redelivered);
        assert_eq!(
            std::fs::read_to_string(event.dir.join("probe/state.json")).expect("read"),
            "original"
        );
        Ok(true)
    })
    .await
    .expect("restore");
    assert!(
        extension_state::pending_moved_state(&imported)
            .await
            .expect("pending")
            .is_none()
    );
}
/// senpi#3987: a delivery copy a late import handler recreated after the state was restored is removed on the
/// session's next open (that session's copies only).
#[tokio::test]
async fn a_late_recreated_delivery_copy_is_removed_on_the_sessions_next_open() {
    let f = Fixture::new().await;
    let state = f._root.path().join("state");
    std::fs::create_dir_all(state.join("probe")).expect("state");
    std::fs::write(state.join("probe/state.json"), "original").expect("write");
    f.export(Some(&state)).await.expect("export state");
    let imported = f.import().await.expect("import");
    extension_state::restore_moved_state(&imported, |_| async move { Ok(true) })
        .await
        .expect("restore");
    let deliveries = imported
        .parent()
        .expect("session dir")
        .join(".move-state/delivery");
    let own = deliveries.join(format!(
        "{}.m1",
        imported.file_stem().expect("stem").to_string_lossy()
    ));
    let other = deliveries.join("another-session.m1");
    std::fs::create_dir_all(own.join("attempt-late")).expect("own late copy");
    std::fs::create_dir_all(other.join("attempt-late")).expect("other late copy");

    extension_state::restore_moved_state(&imported, |_| async move {
        Err("nothing is pending, so no handler runs".to_owned())
    })
    .await
    .expect("nothing pending");

    assert!(!own.exists());
    assert!(other.join("attempt-late").exists());
}
/// A session whose stem extends this one's (`<stem>.sib`) mints `<stem>.sib.<moveId>` folders that also read as
/// `<stem>.` + a dotted move id. Opening the shorter session must leave the longer session's delivery alone.
#[tokio::test]
async fn a_sibling_session_whose_stem_extends_this_one_keeps_its_delivery_folder() {
    let f = Fixture::new().await;
    let state = f._root.path().join("state");
    std::fs::create_dir_all(state.join("probe")).expect("state");
    std::fs::write(state.join("probe/state.json"), "original").expect("write");
    f.export(Some(&state)).await.expect("export state");
    let imported = f.import().await.expect("import");
    extension_state::restore_moved_state(&imported, |_| async move { Ok(true) })
        .await
        .expect("restore");
    let session_dir = imported.parent().expect("session dir");
    let stem = imported
        .file_stem()
        .expect("stem")
        .to_string_lossy()
        .into_owned();
    std::fs::write(session_dir.join(format!("{stem}.sib.jsonl")), "{}\n").expect("sibling session");
    let deliveries = session_dir.join(".move-state/delivery");
    let own = deliveries.join(format!("{stem}.m1"));
    let sibling = deliveries.join(format!("{stem}.sib.m1"));
    std::fs::create_dir_all(own.join("attempt-late")).expect("own late copy");
    std::fs::create_dir_all(sibling.join("attempt-pending")).expect("sibling pending copy");

    extension_state::restore_moved_state(&imported, |_| async move {
        Err("nothing is pending, so no handler runs".to_owned())
    })
    .await
    .expect("nothing pending");

    assert!(!own.exists());
    assert!(sibling.join("attempt-pending").exists());
}

/// senpi#3987: a copy that failed leaves no `delivered` marker, so the next delivery is not reported as a
/// redelivery of state no handler saw.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_copy_leaves_no_delivered_marker() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new().await;
    let state = f._root.path().join("state");
    std::fs::create_dir_all(state.join("probe")).expect("state");
    std::fs::write(state.join("probe/state.json"), "original").expect("write");
    f.export(Some(&state)).await.expect("export state");
    let imported = f.import().await.expect("import");
    let pending = extension_state::pending_moved_state(&imported)
        .await
        .expect("pending")
        .expect("a pending state");
    let probe = pending.dir.join("probe/state.json");
    std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    if std::fs::read(&probe).is_ok() {
        // Permissions do not bind this process (root): the copy cannot be made to fail. Skip
        // explicitly instead of passing vacuously.
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o644)).expect("restore");
        eprintln!("SKIP: session-move copy-failure path needs a non-root process");
        return;
    }
    let failed = extension_state::restore_moved_state(&imported, |_| async move { Ok(true) }).await;
    std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o644)).expect("restore");
    assert!(failed.is_err());
    let bookkeeping = imported
        .parent()
        .expect("session dir")
        .join(".move-state/delivery")
        .join(pending.dir.file_name().expect("name"));
    assert!(!bookkeeping.join("delivered").exists());

    let mut seen = Vec::new();
    extension_state::restore_moved_state(&imported, |event| {
        seen.push(event.redelivered);
        async move { Ok(true) }
    })
    .await
    .expect("restore");
    assert_eq!(seen, [false]);
}

#[tokio::test]
async fn revoked_answer_cannot_reopen_an_already_moved_sender_and_wrong_status_path_is_refused() {
    let f = Fixture::new().await;
    let imported = f.import().await.expect("import");
    assert!(
        import::answer_move_status(&f.ledger, "m1", Some(&f.sender))
            .await
            .is_err()
    );
    f.finish(&MoveStatus::Accepted).await.expect("accepted");
    f.revoke(&imported).await.expect("revoke");
    assert!(
        f.finish(&MoveStatus::AcceptedRevoked)
            .await
            .expect_err("moved")
            .contains("move_already_moved")
    );
}
#[tokio::test]
async fn sealed_attempt_is_the_only_attempt_selected_and_payload_tamper_is_refused() {
    let root = tempfile::tempdir().expect("tempdir");
    let file = root.path().join("s.jsonl");
    std::fs::write(&file, "{\"type\":\"session\",\"id\":\"s\"}\n").expect("session");
    let first = extension_state::prepare_outgoing_state(&file, "m1")
        .await
        .expect("first");
    let second = extension_state::prepare_outgoing_state(&file, "m1")
        .await
        .expect("second");
    assert!(!first.dir.exists());
    append_custom(
        &file,
        ownership::SESSION_RELEASED,
        json!({"move_id":"m1","state_attempt":second.attempt}),
    )
    .await
    .expect("seal");
    assert_eq!(
        extension_state::sealed_outgoing_state_dir(&file, "m1")
            .await
            .expect("sealed"),
        Some(second.dir)
    );
}

#[tokio::test]
async fn payload_changed_after_verification_never_reaches_receiver_state() {
    let f = Fixture::new().await;
    let state = f._root.path().join("state");
    std::fs::create_dir_all(&state).expect("state");
    std::fs::write(state.join("data"), "original").expect("write");
    f.export(Some(&state)).await.expect("export");
    let mutate = |path: &Path| {
        std::fs::write(f.bundle.join("state/data"), "tampered").expect("tamper");
        identity(path)
    };
    let result = import::import_moved_session(import::ImportMovedSessionOptions {
        bundle_dir: &f.bundle,
        target_cwd: &f.receiver,
        ledger: &f.ledger,
        session_dir: Some(&f.receiver),
        sessions_root: None,
        from: None,
        read_identity: Some(&mutate),
    })
    .await;
    assert!(result.expect_err("tampered").contains("changed in transit"));
    assert!(
        !extension_state::moved_state_dir(&f.receiver.join("session.jsonl"), "m1")
            .expect("path")
            .exists()
    );
    assert_eq!(
        f.ledger.answer_status("m1", false).await.expect("status"),
        MoveStatus::Failed {
            reason: move_ledger::FailReason::BundleInvalid
        }
    );
}
// senpi#3680: a bundle for a move this device never readied is declined `chunk_without_ready`, whatever the bundle or
// the folder would have answered: one into another repository, then one that no longer verifies.
#[tokio::test]
async fn a_never_readied_move_is_declined_chunk_without_ready_before_the_bundle_or_folder_is_judged()
 {
    let f = Fixture::new().await;
    let state = f._root.path().join("state");
    std::fs::create_dir_all(&state).expect("state");
    std::fs::write(state.join("data"), "original").expect("write");
    f.export(Some(&state)).await.expect("export");
    let other_repository = |_: &Path| -> Result<Option<RepositoryIdentity>, String> {
        Ok(Some(RepositoryIdentity {
            root_commits: vec!["b".repeat(40)],
            origin_url: None,
        }))
    };
    for tamper in [false, true] {
        if tamper {
            std::fs::write(f.bundle.join("state/data"), "tampered").expect("tamper");
        }
        let never_readied = MoveLedger::new(f._root.path().join(format!("ledger-{tamper}")));
        let reader: import::RepositoryIdentityReader<'_> =
            if tamper { &identity } else { &other_repository };
        let refused = import::import_moved_session(import::ImportMovedSessionOptions {
            bundle_dir: &f.bundle,
            target_cwd: &f.receiver,
            ledger: &never_readied,
            session_dir: Some(&f.receiver),
            sessions_root: None,
            from: None,
            read_identity: Some(reader),
        })
        .await
        .expect_err("never readied");
        assert!(refused.contains("can no longer be imported"), "{refused}");
        assert_eq!(
            never_readied
                .answer_status("m1", false)
                .await
                .expect("status"),
            MoveStatus::Declined {
                reason: move_ledger::DeclineReason::ChunkWithoutReady
            }
        );
        assert!(!f.receiver.join("session.jsonl").exists());
    }
}
#[tokio::test]
async fn live_holder_fences_export_and_move_fences_holder_admission() {
    let f = Fixture::new().await;
    let hold = crate::schedule::runner_lease::hold_session_file(&f.sender, "s1", "/old", true)
        .expect("hold");
    assert!(
        f.export(None)
            .await
            .expect_err("held")
            .contains("ESESSIONHELD")
    );
    drop(hold);
    session_lock::with_session_move_lock(
        &f.sender,
        async {
            assert!(
                crate::schedule::runner_lease::hold_session_file(&f.sender, "s1", "/old", true)
                    .is_err()
            );
            Ok(())
        },
        None,
    )
    .await
    .expect("move lock");
}
#[tokio::test]
async fn status_refuses_non_import_file_but_missing_path_uses_ledger() {
    let f = Fixture::new().await;
    assert!(
        import::answer_move_status(&f.ledger, "m1", Some(&f.sender))
            .await
            .is_err()
    );
    assert_eq!(
        import::answer_move_status(&f.ledger, "m1", Some(&f.receiver.join("missing")))
            .await
            .expect("missing"),
        MoveStatus::Receiving
    );
    assert_eq!(
        f.ledger
            .answer_status("m1", false)
            .await
            .expect("unchanged"),
        MoveStatus::Receiving
    );
}
#[test]
fn payload_parser_checks_kind_prefix_and_traversal() {
    let root = tempfile::tempdir().expect("tempdir");
    let base = json!({"format":1,"moveId":"m1","sessionId":"s1","sessionFileName":"s1.jsonl","sourceCwd":"/x","session":{"path":"files/session.jsonl","sha256":"x"}});
    for (kind, path) in [
        ("unknown", "state/x"),
        ("extension-state", "files/x"),
        ("extension-state", "state/../x"),
        ("extension-state", "state/..\\x"),
    ] {
        let mut manifest = base.clone();
        manifest["payloads"] = json!([{"kind":kind,"files":[{"path":path,"sha256":"x"}]}]);
        std::fs::write(
            root.path().join(bundle::MANIFEST_FILE),
            manifest.to_string(),
        )
        .expect("manifest");
        assert!(bundle::read_manifest(root.path()).is_err());
    }
    let mut manifest = base;
    manifest["payloads"] =
        json!([{"kind":"extension-state","files":[{"path":"state/probe/data","sha256":"x"}]}]);
    std::fs::write(
        root.path().join(bundle::MANIFEST_FILE),
        manifest.to_string(),
    )
    .expect("manifest");
    assert_eq!(
        bundle::read_manifest(root.path())
            .expect("known payload")
            .payloads
            .len(),
        1
    );
}

#[tokio::test]
async fn sealed_release_payload_is_discovered_without_a_caller_override() {
    let f = Fixture::new().await;
    let staged = extension_state::prepare_outgoing_state(&f.sender, "m1")
        .await
        .expect("stage");
    std::fs::write(staged.dir.join("extension.json"), "state").expect("state");
    append_custom(
        &f.sender,
        ownership::SESSION_RELEASED,
        json!({"reason":"move","move_id":"m1","state_attempt":staged.attempt}),
    )
    .await
    .expect("seal");
    let manifest = f.export(None).await.expect("export sealed state");
    assert!(
        manifest
            .payloads
            .iter()
            .flat_map(|payload| payload.files.iter())
            .any(|entry| entry.path.contains("extension.json"))
    );
}

fn write_session_file(path: &Path, id: &str, released_by: Option<&str>) {
    let mut lines = vec![json!({"type":"session","id":id,"cwd":"/old"}).to_string()];
    if let Some(move_id) = released_by {
        lines.push(
            json!({"type":"custom","customType":ownership::SESSION_RELEASED,"data":{"reason":"move","move_id":move_id,"session_id":id,"target":"receiver"}})
                .to_string(),
        );
    }
    std::fs::write(path, format!("{}\n", lines.join("\n"))).expect("session file");
}

fn session_text(path: &Path) -> String {
    std::fs::read_to_string(path).expect("session text")
}

/// `prepare` compares the repository the sender recorded with the folder's own, which only a checkout has.
fn checkout_identity(dir: &Path) -> RepositoryIdentity {
    std::fs::create_dir_all(dir).expect("checkout folder");
    git(dir, &["init", "-q"]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", "root"]);
    RepositoryIdentity {
        root_commits: vec![git(dir, &["rev-list", "--max-parents=0", "HEAD"])],
        origin_url: None,
    }
}

/// A `prepare` of move `m1` that names session `s1` and its file, as the fixture's bundle does.
async fn prepare_naming(
    ledger: &MoveLedger,
    cwd: &Path,
    repository: &RepositoryIdentity,
    session_dir: &Path,
) -> Result<MoveRecord, String> {
    prepare::prepare_move(prepare::PrepareMoveOptions {
        ledger,
        move_id: "m1",
        cwd: Some(cwd),
        repository: Some(repository),
        landing: Some(prepare::PrepareLanding {
            session_id: "s1",
            session_file_name: "session.jsonl",
            session_dir,
            sessions_root: None,
        }),
    })
    .await
}

/// The import of the fixture's bundle into `landing_dir`, on a receiver ledger of its own.
async fn import_into(f: &Fixture, landing_dir: &Path) -> Result<PathBuf, String> {
    let ledger = MoveLedger::new(f._root.path().join("import-ledger"));
    ledger.prepare("m1").await.expect("ready import");
    import::import_moved_session(import::ImportMovedSessionOptions {
        bundle_dir: &f.bundle,
        target_cwd: &f.receiver,
        ledger: &ledger,
        session_dir: Some(landing_dir),
        sessions_root: None,
        from: Some("sender"),
        read_identity: Some(&identity),
    })
    .await
}

/// senpi#10114: an id a writable session file in any project's folder already carries is refused
/// `move_target_occupied`, even when the landing file's own name does not show it; a sealed copy does not refuse.
#[tokio::test]
async fn refuse_second_session_refuses_an_id_another_project_folder_carries() {
    let root = tempfile::tempdir().expect("tempdir");
    let sessions_root = root.path().join("sessions");
    let other_project = sessions_root.join("--other--");
    let landing_dir = sessions_root.join("--target--");
    std::fs::create_dir_all(&other_project).expect("other project");
    std::fs::create_dir_all(&landing_dir).expect("landing dir");
    let other = other_project.join("2026-01-01T00-00-00-000Z_dup.jsonl");
    write_session_file(&other, "dup", None);
    let target = landing_dir.join("session.jsonl");
    let refused =
        landing_occupied::refuse_second_session(&target, "dup", &landing_dir, Some(&sessions_root))
            .await
            .expect_err("a second session with the id is refused");
    assert!(refused.contains("move_target_occupied"), "{refused}");
    assert!(
        refused.contains(&other.to_string_lossy().into_owned()),
        "{refused}"
    );
    // The landing file itself is never a second session.
    let own = landing_dir.join("2026-01-01T00-00-00-000Z_own.jsonl");
    write_session_file(&own, "own", None);
    landing_occupied::refuse_second_session(&own, "own", &landing_dir, Some(&sessions_root))
        .await
        .expect("the landing file itself does not refuse");
    // A sealed copy of the id is not a writable session, so it does not refuse.
    write_session_file(&other, "dup", Some("move-earlier"));
    landing_occupied::refuse_second_session(&target, "dup", &landing_dir, Some(&sessions_root))
        .await
        .expect("a sealed copy does not refuse");
}

/// senpi#10114: both the prepare that names the session and the import look in every project's folder for a
/// writable session carrying the bundle's id.
#[tokio::test]
async fn prepare_and_import_refuse_an_id_another_project_folder_carries() {
    let f = Fixture::new().await;
    let repo = f._root.path().join("checkout");
    let repository = checkout_identity(&repo);
    let sessions_root = f._root.path().join("sessions");
    let other_project = sessions_root.join("--other--");
    std::fs::create_dir_all(&other_project).expect("other project");
    write_session_file(
        &other_project.join("2026-01-01T00-00-00-000Z_s1.jsonl"),
        "s1",
        None,
    );
    let landing_dir = f._root.path().join("landing");
    std::fs::create_dir_all(&landing_dir).expect("landing dir");
    let prepare_ledger = MoveLedger::new(f._root.path().join("prepare-ledger"));
    let refused = prepare::prepare_move(prepare::PrepareMoveOptions {
        ledger: &prepare_ledger,
        move_id: "m1",
        cwd: Some(&repo),
        repository: Some(&repository),
        landing: Some(prepare::PrepareLanding {
            session_id: "s1",
            session_file_name: "session.jsonl",
            session_dir: &landing_dir,
            sessions_root: Some(&sessions_root),
        }),
    })
    .await
    .expect_err("prepare refuses a second session");
    assert!(refused.contains("move_target_occupied"), "{refused}");
    let import_ledger = MoveLedger::new(f._root.path().join("import-ledger"));
    import_ledger.prepare("m1").await.expect("ready import");
    let refused = import::import_moved_session(import::ImportMovedSessionOptions {
        bundle_dir: &f.bundle,
        target_cwd: &f.receiver,
        ledger: &import_ledger,
        session_dir: Some(&landing_dir),
        sessions_root: Some(&sessions_root),
        from: Some("sender"),
        read_identity: Some(&identity),
    })
    .await
    .expect_err("import refuses a second session");
    assert!(refused.contains("move_target_occupied"), "{refused}");
    assert!(
        !landing_dir.join("session.jsonl").exists(),
        "a refused import lands nothing"
    );
}

#[tokio::test]
async fn prepare_and_import_answer_an_occupied_landing_file_the_same_way() {
    for (case, id, released_by, expected) in [
        (
            "another writable session",
            "s2",
            None,
            LandingFile::Occupied,
        ),
        (
            "a writable copy of the same session",
            "s1",
            None,
            LandingFile::Occupied,
        ),
        (
            "a sealed copy of another session",
            "s2",
            Some("move-earlier"),
            LandingFile::Occupied,
        ),
        (
            "a sealed predecessor of this session",
            "s1",
            Some("move-earlier"),
            LandingFile::Predecessor,
        ),
    ] {
        let f = Fixture::new().await;
        let repository = checkout_identity(&f.receiver);
        let landing_dir = f.receiver.join("custom-sessions");
        std::fs::create_dir_all(&landing_dir).expect("landing folder");
        let landing = landing_dir.join("session.jsonl");
        write_session_file(&landing, id, released_by);
        let before = session_text(&landing);
        assert_eq!(
            landing_occupied::landing_file(&landing, "s1")
                .await
                .expect("landing file"),
            expected,
            "{case}"
        );

        let ledger = MoveLedger::new(f._root.path().join("prepare-ledger"));
        let readied = prepare_naming(&ledger, &f.receiver, &repository, &landing_dir).await;
        assert_eq!(session_text(&landing), before, "prepare only reads: {case}");
        let imported = import_into(&f, &landing_dir).await;

        match expected {
            LandingFile::Occupied => {
                assert!(
                    readied
                        .expect_err("occupied")
                        .contains("move_target_occupied"),
                    "{case}"
                );
                assert!(
                    ledger.current_record("m1").expect("record").is_none(),
                    "nothing is readied: {case}"
                );
                assert!(
                    imported
                        .expect_err("occupied import")
                        .contains("move_target_occupied"),
                    "{case}"
                );
                assert_eq!(session_text(&landing), before, "{case}");
            }
            LandingFile::Predecessor => {
                assert!(matches!(readied, Ok(MoveRecord::Ready { .. })), "{case}");
                imported.expect("the import replaces a sealed predecessor");
                assert_ne!(session_text(&landing), before, "{case}");
            }
            LandingFile::Free => unreachable!("{case}"),
        }
    }
}

#[tokio::test]
async fn a_landing_file_that_holds_no_session_keeps_the_place() {
    for (case, text) in [
        ("an empty file", ""),
        ("text that is no session", "not a session\n"),
        (
            "an entry with no session header",
            "{\"type\":\"message\",\"id\":\"m1\"}\n",
        ),
    ] {
        let f = Fixture::new().await;
        let repository = checkout_identity(&f.receiver);
        let landing = f.receiver.join("session.jsonl");
        std::fs::write(&landing, text).expect("landing text");
        assert_eq!(
            landing_occupied::landing_file(&landing, "s1")
                .await
                .expect("landing file"),
            LandingFile::Occupied,
            "{case}"
        );

        let ledger = MoveLedger::new(f._root.path().join("prepare-ledger"));
        let readied = prepare_naming(&ledger, &f.receiver, &repository, &f.receiver).await;
        assert!(
            readied
                .expect_err("occupied")
                .contains("move_target_occupied"),
            "{case}"
        );
        assert!(
            ledger.current_record("m1").expect("record").is_none(),
            "{case}"
        );
        let imported = import_into(&f, &f.receiver).await;
        assert!(
            imported
                .expect_err("occupied import")
                .contains("move_target_occupied"),
            "{case}"
        );
        assert_eq!(session_text(&landing), text, "{case}");
    }
}

#[tokio::test]
async fn a_free_landing_place_does_not_clean_up_the_session_before_the_import_lands() {
    let f = Fixture::new().await;
    assert_eq!(
        landing_occupied::landing_file(&f.receiver.join("session.jsonl"), "s1")
            .await
            .expect("landing file"),
        LandingFile::Free
    );
    let blob = f
        .receiver
        .join("resident-blobs")
        .join("s1")
        .join("keep.bin");
    std::fs::create_dir_all(blob.parent().expect("parent")).expect("blob folder");
    std::fs::write(&blob, "kept").expect("blob");

    f.import().await.expect("import onto a free place");

    assert_eq!(std::fs::read_to_string(&blob).expect("blob"), "kept");
}

#[tokio::test]
async fn the_repository_refusal_comes_before_the_landing_refusal() {
    let f = Fixture::new().await;
    let _checkout = checkout_identity(&f.receiver);
    let recorded = RepositoryIdentity {
        root_commits: vec!["b".repeat(40)],
        origin_url: None,
    };
    write_session_file(&f.receiver.join("session.jsonl"), "s2", None);
    let ledger = MoveLedger::new(f._root.path().join("prepare-ledger"));

    let refused = prepare_naming(&ledger, &f.receiver, &recorded, &f.receiver).await;

    assert!(
        refused
            .expect_err("another repository")
            .contains("move_repository_mismatch")
    );
    assert!(ledger.current_record("m1").expect("record").is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_at_the_landing_place_keeps_it_whatever_it_leads_to() {
    let f = Fixture::new().await;
    let repository = checkout_identity(&f.receiver);
    let landing_dir = f.receiver.join("custom-sessions");
    std::fs::create_dir_all(&landing_dir).expect("landing folder");
    let sealed = landing_dir.join("sealed.jsonl");
    write_session_file(&sealed, "s1", Some("move-earlier"));
    // The fixture's bundle names its file session.jsonl, so the link stands where the import would land.
    let landing = landing_dir.join("session.jsonl");
    std::os::unix::fs::symlink(&sealed, &landing).expect("link");
    assert_eq!(
        landing_occupied::landing_file(&landing, "s1")
            .await
            .expect("landing file"),
        LandingFile::Occupied
    );

    let ledger = MoveLedger::new(f._root.path().join("prepare-ledger"));
    let readied = prepare_naming(&ledger, &f.receiver, &repository, &landing_dir).await;
    let imported = import_into(&f, &landing_dir).await;

    assert!(
        readied
            .expect_err("occupied")
            .contains("move_target_occupied")
    );
    assert!(
        imported
            .expect_err("occupied import")
            .contains("move_target_occupied")
    );
    assert!(
        std::fs::symlink_metadata(&landing)
            .expect("link")
            .file_type()
            .is_symlink()
    );
    // A link that leads nowhere and a folder keep the place as well, and neither is read.
    let dangling = landing_dir.join("dangling.jsonl");
    std::os::unix::fs::symlink(landing_dir.join("nowhere.jsonl"), &dangling)
        .expect("dangling link");
    let folder = landing_dir.join("folder.jsonl");
    std::fs::create_dir(&folder).expect("folder");
    for place in [&dangling, &folder] {
        assert_eq!(
            landing_occupied::landing_file(place, "s1")
                .await
                .expect("landing file"),
            LandingFile::Occupied
        );
    }
}

/// Rewrites the session's id in its header and in the entries that seal it, so the file still counts as held
/// by its move under the new id.
fn with_session_id(file: &Path, id: &str) {
    let lines: Vec<String> = session_text(file)
        .lines()
        .map(|line| {
            let mut entry: serde_json::Value = serde_json::from_str(line).expect("entry");
            if entry["type"] == "session" {
                entry["id"] = json!(id);
            } else if entry["customType"] == ownership::SESSION_RELEASED {
                entry["data"]["session_id"] = json!(id);
            }
            serde_json::to_string(&entry).expect("entry")
        })
        .collect();
    std::fs::write(file, format!("{}\n", lines.join("\n"))).expect("rewritten session");
}

// senpi#3680: the TS case sealed by an older engine (a release naming no session, a blank header id) is refused
// earlier here: `held_by_move` does not count such a file as held, see
// `an_entry_without_a_session_id_does_not_count_as_held`. What `finish` adds is that an id both sides agree on
// but no receiver accepts is refused before any entry names the session.
#[tokio::test]
async fn finish_refuses_a_session_id_no_receiver_accepts_before_it_writes_anything() {
    for answer in [
        MoveStatus::Accepted,
        MoveStatus::Declined {
            reason: move_ledger::DeclineReason::NoRecord,
        },
    ] {
        let f = Fixture::new().await;
        with_session_id(&f.sender, &"a".repeat(129));
        let before = session_text(&f.sender);

        let refused = f.finish(&answer).await;

        assert!(
            refused
                .expect_err("an id no receiver accepts")
                .contains("could not be verified"),
            "{answer:?}"
        );
        assert_eq!(session_text(&f.sender), before, "{answer:?}");
        assert!(f.bundle.exists(), "nothing was discarded: {answer:?}");
    }
}

#[tokio::test]
async fn export_of_a_session_with_another_sessions_blob_beside_it_carries_none_of_it() {
    let root = tempfile::tempdir().expect("tempdir");
    let sender = root.path().join("sender/session.jsonl");
    std::fs::create_dir_all(sender.parent().expect("parent")).expect("sender dir");
    std::fs::write(
        &sender,
        format!("{}\n", json!({"type":"session","id":"s1","cwd":"/old"})),
    )
    .expect("session");
    append_custom(
        &sender,
        "repository-identity",
        json!({"rootCommits":["a".repeat(40)]}),
    )
    .await
    .expect("identity");
    let resident = sender
        .parent()
        .expect("sender dir")
        .join("resident-blobs")
        .join("s2");
    std::fs::create_dir_all(&resident).expect("resident dir");
    std::fs::write(resident.join("secret.bin"), "other session's blob").expect("decoy blob");
    let bundle_dir = root.path().join("bundle");
    let manifest = export::export_session_for_move(export::ExportSessionForMoveOptions {
        session_file: &sender,
        move_id: "m1",
        target: "receiver",
        dropped_user_messages: &[],
        bundle_dir: &bundle_dir,
        extension_state_dir: None,
        resolve_extension_state: None,
        guard: None,
        locked_guard: None,
    })
    .await
    .expect("export");
    let bundled: Vec<String> = manifest
        .payloads
        .iter()
        .flat_map(|payload| payload.files.iter().map(|file| file.path.clone()))
        .collect();
    assert!(bundled.iter().all(|path| !path.contains("another-session")
        && !path.contains("resident-blobs/s2")
        && !path.ends_with("secret.bin")));
    let mut files = Vec::new();
    collect_bundle_files(&bundle_dir, &bundle_dir, &mut files);
    assert!(files.iter().any(|path| path == bundle::MANIFEST_FILE));
    assert!(files.iter().all(|path| !path.contains("another-session")
        && !path.contains("resident-blobs/s2")
        && !path.ends_with("secret.bin")));
}

fn collect_bundle_files(dir: &Path, base: &Path, out: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).expect("bundle") {
        let entry = entry.expect("entry");
        let path = entry.path();
        if path.is_dir() {
            collect_bundle_files(&path, base, out);
        } else {
            out.push(
                path.strip_prefix(base)
                    .expect("relative")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
}

#[tokio::test]
async fn reclaim_of_a_lost_release_reply_restores_each_message_exactly_once() {
    let root = tempfile::tempdir().expect("tempdir");
    let sender = root.path().join("sender/session.jsonl");
    std::fs::create_dir_all(sender.parent().expect("parent")).expect("sender dir");
    std::fs::write(
        &sender,
        format!("{}\n", json!({"type":"session","id":"s1","cwd":"/old"})),
    )
    .expect("session");
    append_custom(
        &sender,
        "repository-identity",
        json!({"rootCommits":["a".repeat(40)]}),
    )
    .await
    .expect("identity");
    // Simulate a release that sealed the move and recorded two queued messages, whose reply was lost.
    append_custom(
        &sender,
        ownership::SESSION_RELEASED,
        json!({"reason":"move","move_id":"m1","session_id":"s1","state_attempt":"att-1","target":"receiver","dropped_user_message_count":2}),
    )
    .await
    .expect("seal");
    let owner = dropped_input_record::DroppedInputOwner {
        session_id: "s1".into(),
        attempt: "att-1".into(),
    };
    dropped_input_record::write_dropped_input_record(
        &sender,
        "m1",
        &owner,
        &["alpha".into(), "beta".into()],
    )
    .await
    .expect("record");
    let bundle = root.path().join("bundle"); // no bundle: export never completed
    finish::finish_move(finish::FinishMoveOptions {
        session_file: &sender,
        bundle_dir: &bundle,
        move_id: "m1",
        answer: &MoveStatus::Failed {
            reason: move_ledger::FailReason::ImportFailed,
        },
        guard: None,
    })
    .await
    .expect("finish");
    assert_eq!(
        entries(&sender)
            .await
            .iter()
            .filter(|e| {
                e["customType"] == "pending_input_transition"
                    && e["data"]["input"]["clientMessageId"] == "move:m1:0"
            })
            .count(),
        1
    );
    assert_eq!(
        entries(&sender)
            .await
            .iter()
            .filter(|e| {
                e["customType"] == "pending_input_transition"
                    && e["data"]["input"]["clientMessageId"] == "move:m1:1"
            })
            .count(),
        1
    );
    // Repeat finish must not add a second copy of either message.
    finish::finish_move(finish::FinishMoveOptions {
        session_file: &sender,
        bundle_dir: &bundle,
        move_id: "m1",
        answer: &MoveStatus::Failed {
            reason: move_ledger::FailReason::ImportFailed,
        },
        guard: None,
    })
    .await
    .expect("repeat finish");
    assert_eq!(
        entries(&sender)
            .await
            .iter()
            .filter(|e| {
                e["customType"] == "pending_input_transition"
                    && e["data"]["input"]["clientMessageId"] == "move:m1:0"
            })
            .count(),
        1
    );
    assert_eq!(
        entries(&sender)
            .await
            .iter()
            .filter(|e| {
                e["customType"] == "pending_input_transition"
                    && e["data"]["input"]["clientMessageId"] == "move:m1:1"
            })
            .count(),
        1
    );
}

#[tokio::test]
async fn an_export_that_failed_before_its_manifest_still_reclaims_from_the_dropped_record() {
    let root = tempfile::tempdir().expect("tempdir");
    let sender = root.path().join("sender/session.jsonl");
    std::fs::create_dir_all(sender.parent().expect("parent")).expect("sender dir");
    std::fs::write(
        &sender,
        format!("{}\n", json!({"type":"session","id":"s1","cwd":"/old"})),
    )
    .expect("session");
    append_custom(
        &sender,
        ownership::SESSION_RELEASED,
        json!({"reason":"move","move_id":"m1","session_id":"s1","state_attempt":"att-1","target":"receiver","dropped_user_message_count":1}),
    )
    .await
    .expect("seal");
    let owner = dropped_input_record::DroppedInputOwner {
        session_id: "s1".into(),
        attempt: "att-1".into(),
    };
    dropped_input_record::write_dropped_input_record(&sender, "m1", &owner, &["only".into()])
        .await
        .expect("record");
    // Bundle directory exists but holds no manifest (export failed before writing it).
    let bundle = root.path().join("bundle");
    std::fs::create_dir_all(&bundle).expect("bundle dir");
    finish::finish_move(finish::FinishMoveOptions {
        session_file: &sender,
        bundle_dir: &bundle,
        move_id: "m1",
        answer: &MoveStatus::Failed {
            reason: move_ledger::FailReason::ImportFailed,
        },
        guard: None,
    })
    .await
    .expect("finish");
    assert_eq!(
        entries(&sender)
            .await
            .iter()
            .filter(|e| {
                e["customType"] == "pending_input_transition"
                    && e["data"]["input"]["clientMessageId"] == "move:m1:0"
            })
            .count(),
        1
    );
}

#[tokio::test]
async fn a_corrupted_dropped_record_is_refused() {
    let root = tempfile::tempdir().expect("tempdir");
    let session = root.path().join("session.jsonl");
    std::fs::write(
        &session,
        format!("{}\n", json!({"type":"session","id":"s1"})),
    )
    .expect("session");
    append_custom(
        &session,
        ownership::SESSION_RELEASED,
        json!({"reason":"move","move_id":"m1","session_id":"s1","state_attempt":"att-1","dropped_user_message_count":2}),
    )
    .await
    .expect("seal");
    let dir = session.parent().unwrap().join(".move-state/dropped");
    std::fs::create_dir_all(&dir).expect("dir");
    // corrupt JSON
    std::fs::write(dir.join("session.m1.att-1.json"), "{not json").expect("write");
    let err = dropped_input_record::read_dropped_input_record(&session, "m1")
        .await
        .unwrap_err();
    assert_eq!(err.code, dropped_input_record::DROPPED_INPUT_RECORD_CODE);
    // missing record with owed>0 and no requeue → refused
    std::fs::remove_file(dir.join("session.m1.att-1.json")).unwrap();
    let err = dropped_input_record::read_dropped_input_record(&session, "m1")
        .await
        .unwrap_err();
    assert_eq!(err.code, dropped_input_record::DROPPED_INPUT_RECORD_CODE);
    // a record whose attempt disagrees with the seal, while owed>0, is refused
    let bad =
        r#"{"format":1,"moveId":"m1","sessionId":"s1","attempt":"other","userMessages":["x"]}"#;
    std::fs::write(dir.join("session.m1.att-1.json"), bad).expect("write");
    let err = dropped_input_record::read_dropped_input_record(&session, "m1")
        .await
        .unwrap_err();
    assert_eq!(err.code, dropped_input_record::DROPPED_INPUT_RECORD_CODE);
}

#[tokio::test]
async fn restore_skips_unrelated_neighbor_incoming_state_and_delivers_late_arrival() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().to_string_lossy().into_owned();
    let mut writer = crate::session_manager::SessionManager::create(&dir, Some(&dir), None);
    writer.persist_header_now().expect("persist");
    let kept = writer.append_message(json!({"role":"user","content":"kept","timestamp":1}));
    let kept_id = kept["id"].as_str().expect("id").to_owned();
    writer.append_compaction("summary", &kept_id, 10, None, None, None);
    let file = PathBuf::from(writer.session_file().expect("file"));
    drop(writer);

    let neighbor = tmp.path().join(".move-state/in/other.move-1");
    std::fs::create_dir_all(&neighbor).expect("neighbor");
    let session = crate::session_manager::SessionManager::open(
        &file.to_string_lossy(),
        Some(&dir),
        None,
        None,
    )
    .expect("open");
    assert!(!session.malformed_move_id_at_load());

    let mut delivered = Vec::new();
    extension_state::restore_moved_state_with_mark(
        &file,
        Some(session.malformed_move_id_at_load()),
        |event| {
            delivered.push(event.move_id);
            async move { Ok(true) }
        },
        |_| Ok(()),
    )
    .await
    .expect("skip");
    assert!(delivered.is_empty());
    assert!(neighbor.exists());

    append_custom(
        &file,
        ownership::SESSION_MOVED_IN,
        json!({"move_id":"late"}),
    )
    .await
    .expect("move in");
    let late_dir = extension_state::moved_state_dir(&file, "late").expect("dir");
    std::fs::create_dir_all(late_dir.join("probe")).expect("probe dir");
    std::fs::write(late_dir.join("probe/state.json"), "{}").expect("state");
    extension_state::restore_moved_state_with_mark(
        &file,
        Some(session.malformed_move_id_at_load()),
        |event| {
            delivered.push(event.move_id);
            async move { Ok(false) }
        },
        |_| Ok(()),
    )
    .await
    .expect("late arrival");
    assert_eq!(delivered, ["late"]);
}

#[tokio::test]
async fn restore_checks_late_receipt_and_rejects_malformed_move_id_without_payload() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().to_string_lossy().into_owned();
    let mut writer = crate::session_manager::SessionManager::create(&dir, Some(&dir), None);
    writer.persist_header_now().expect("persist");
    let file = PathBuf::from(writer.session_file().expect("file"));
    drop(writer);

    append_custom(
        &file,
        ownership::SESSION_MOVED_IN,
        json!({"move_id":"received"}),
    )
    .await
    .expect("move in");
    let received_dir = extension_state::moved_state_dir(&file, "received").expect("dir");
    std::fs::create_dir_all(received_dir.join("probe")).expect("probe");
    std::fs::write(received_dir.join("probe/state.json"), "{}").expect("state");

    let mut session = crate::session_manager::SessionManager::open(
        &file.to_string_lossy(),
        Some(&dir),
        None,
        None,
    )
    .expect("open");
    assert!(!session.malformed_move_id_at_load());
    append_custom(
        &file,
        extension_state::MOVED_STATE_RESTORED,
        json!({"move_id":"received"}),
    )
    .await
    .expect("late receipt");
    let mut called = false;
    extension_state::restore_moved_state_with_mark(
        &file,
        Some(session.malformed_move_id_at_load()),
        |_| {
            called = true;
            async move { Ok(true) }
        },
        |_| Ok(()),
    )
    .await
    .expect("receipt suppresses delivery");
    assert!(!called);

    session.append_custom(
        ownership::SESSION_MOVED_IN,
        Some(json!({"move_id":"../bad"})),
    );
    assert!(session.malformed_move_id_at_load());
    let rejected = extension_state::restore_moved_state_with_mark(
        &file,
        Some(session.malformed_move_id_at_load()),
        |_| {
            called = true;
            async move { Ok(true) }
        },
        |_| Ok(()),
    )
    .await;
    assert!(rejected.is_err());
    assert!(!called);

    session.append_custom(
        extension_state::MOVED_STATE_RESTORED,
        Some(json!({"move_id":"../bad"})),
    );
    session.append_custom(
        ownership::SESSION_MOVED_IN,
        Some(json!({"move_id":"../bad"})),
    );
    extension_state::restore_moved_state_with_mark(
        &file,
        Some(session.malformed_move_id_at_load()),
        |_| {
            called = true;
            async move { Ok(true) }
        },
        |_| Ok(()),
    )
    .await
    .expect("earlier receipt suppresses malformed move");
    assert!(!called);

    session.append_custom(
        ownership::SESSION_MOVED_IN,
        Some(json!({"move_id":"clean-1"})),
    );
    assert!(!session.malformed_move_id_at_load());
}
