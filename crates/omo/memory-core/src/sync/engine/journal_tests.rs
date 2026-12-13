use super::*;
use crate::sync::engine::ports::EntryKind;

fn entry(seq: u64) -> PulledEntry {
    PulledEntry {
        seq,
        kind: EntryKind::Batch,
        batch_id: Some(format!("b{seq}")),
        digest: "d".into(),
        object_id: "o".into(),
        author: "device:x".into(),
    }
}

#[test]
fn state_defaults_then_round_trips_a_patch() -> Result<(), Box<dyn std::error::Error>> {
    let git = tempfile::tempdir()?;
    let journal = SyncJournal::new(git.path());
    assert_eq!(journal.state()?, EngineState::default());
    journal.update_state(|s| {
        s.applied = 4;
        s.paused = Some(Paused {
            seq: 5,
            code: RefusalCode::SequenceGap,
        });
    })?;
    let state = journal.state()?;
    assert_eq!(state.applied, 4);
    assert_eq!(
        state.paused,
        Some(Paused {
            seq: 5,
            code: RefusalCode::SequenceGap
        })
    );
    Ok(())
}

#[test]
fn incoming_lists_in_seq_order_and_drops() -> Result<(), Box<dyn std::error::Error>> {
    let git = tempfile::tempdir()?;
    let journal = SyncJournal::new(git.path());
    for seq in [3, 1, 2] {
        journal.put_incoming(&IncomingRecord {
            entry: entry(seq),
            stage: IncomingStage::Verified,
            items: vec![],
            snapshot: false,
        })?;
    }
    let seqs: Vec<u64> = journal.incoming()?.iter().map(|r| r.entry.seq).collect();
    assert_eq!(seqs, vec![1, 2, 3]);
    journal.drop_incoming(2)?;
    let seqs: Vec<u64> = journal.incoming()?.iter().map(|r| r.entry.seq).collect();
    assert_eq!(seqs, vec![1, 3]);
    Ok(())
}

#[test]
fn render_landed_reads_the_staged_file_per_record_kind() -> Result<(), Box<dyn std::error::Error>> {
    let git = tempfile::tempdir()?;
    let journal = SyncJournal::new(git.path());
    let write = RenderRecord {
        seq: 1,
        key: "k".into(),
        frontier: "f".into(),
        hash: "h".into(),
        text: Some("t".into()),
    };
    let delete = RenderRecord {
        seq: 2,
        key: "k".into(),
        frontier: "f".into(),
        hash: "h".into(),
        text: None,
    };
    journal.append_render("c", &write)?;
    journal.append_render("c", &delete)?;
    assert_eq!(journal.next_render_seq("c")?, 3);
    super::super::atomic::write_atomic(&journal.staged_path("c", 1), b"t")?;
    assert!(!journal.render_landed("c", &write));
    assert!(!journal.render_landed("c", &delete));
    std::fs::remove_file(journal.staged_path("c", 1))?;
    super::super::atomic::write_atomic(&journal.staged_path("c", 2), b"")?;
    assert!(journal.render_landed("c", &write));
    assert!(journal.render_landed("c", &delete));
    journal.clear_renders(None)?;
    assert!(journal.renders("c")?.is_empty());
    Ok(())
}

#[test]
fn record_applied_skips_unnamed_entries_and_retire_moves_the_dir()
-> Result<(), Box<dyn std::error::Error>> {
    let git = tempfile::tempdir()?;
    let journal = SyncJournal::new(git.path());
    let mut unnamed = entry(2);
    unnamed.batch_id = None;
    journal.record_applied(&[entry(1), unnamed])?;
    assert_eq!(
        journal.applied()?.keys().cloned().collect::<Vec<_>>(),
        vec!["b1".to_string()]
    );
    journal.retire()?;
    assert!(!journal.dir.exists());
    journal.retire()?;
    Ok(())
}

#[test]
fn base64_round_trips() -> Result<(), EngineError> {
    assert_eq!(from_base64(&to_base64(&[0, 255, 7]))?, vec![0, 255, 7]);
    Ok(())
}

#[test]
fn a_state_file_without_an_account_still_loads() -> Result<(), Box<dyn std::error::Error>> {
    let git = tempfile::tempdir()?;
    let journal = SyncJournal::new(git.path());
    super::super::atomic::write_atomic(
        &journal.dir.join("state.json"),
        br#"{"applied":3,"peer":"device:x"}"#,
    )?;
    let state = journal.state()?;
    assert_eq!(state.applied, 3);
    assert_eq!(state.peer.as_deref(), Some("device:x"));
    assert_eq!(state.account, None);
    Ok(())
}

fn sealed_pending() -> PendingOps {
    PendingOps {
        items: vec![WireItem {
            key: "notes.md".into(),
            ops: "b3Bz".into(),
        }],
        outgoing: Some(OutgoingBatch {
            batch_id: "b1".into(),
            base_seq: 4,
            digest: "d".into(),
            bytes: "eA==".into(),
            upload_id: None,
            epoch: 2,
            link: "l".into(),
            record_sig: "s".into(),
            stage: OutgoingStage::Sealed,
            items: vec![],
        }),
    }
}

#[test]
fn an_account_switch_parks_the_previous_accounts_sealed_batch_and_a_switch_back_restores_it()
-> Result<(), Box<dyn std::error::Error>> {
    let git = tempfile::tempdir()?;
    let journal = SyncJournal::new(git.path());
    journal.claim_account(Some("acc_a"))?;
    journal.set_pending(&sealed_pending())?;
    journal.claim_account(Some("acc_b"))?;
    assert_eq!(journal.state()?.account.as_deref(), Some("acc_b"));
    assert_eq!(journal.pending()?, PendingOps::default());
    journal.claim_account(Some("acc_a"))?;
    assert_eq!(journal.state()?.account.as_deref(), Some("acc_a"));
    assert_eq!(journal.pending()?, sealed_pending());
    Ok(())
}

#[test]
fn a_retired_journal_keeps_the_account_stamp() -> Result<(), Box<dyn std::error::Error>> {
    let git = tempfile::tempdir()?;
    let journal = SyncJournal::new(git.path());
    journal.claim_account(Some("acc_a"))?;
    journal.retire()?;
    assert_eq!(journal.state()?.account.as_deref(), Some("acc_a"));
    Ok(())
}

#[test]
fn an_unowned_journal_quarantines_its_sealed_batch_when_an_account_claims_it()
-> Result<(), Box<dyn std::error::Error>> {
    let git = tempfile::tempdir()?;
    let journal = SyncJournal::new(git.path());
    // A journal an older version wrote: pending work, no account recorded.
    journal.set_pending(&sealed_pending())?;
    journal.claim_account(Some("acc_b"))?;
    assert_eq!(journal.state()?.account.as_deref(), Some("acc_b"));
    assert_eq!(journal.pending()?, PendingOps::default());
    Ok(())
}

#[test]
fn a_switch_cut_short_after_the_stamp_still_restores_the_accounts_parked_ops()
-> Result<(), Box<dyn std::error::Error>> {
    let git = tempfile::tempdir()?;
    let journal = SyncJournal::new(git.path());
    journal.claim_account(Some("acc_a"))?;
    journal.set_pending(&sealed_pending())?;
    journal.claim_account(Some("acc_b"))?;
    // Back to acc_a, but as if the process died right after the stamp moved: acc_b's (empty)
    // work is aside, the stamp says acc_a, and acc_a's parked ops are not restored yet.
    journal.update_state(|s| s.account = Some("acc_a".into()))?;
    journal.claim_account(Some("acc_a"))?;
    assert_eq!(journal.pending()?, sealed_pending());
    // A repeated claim is a no-op: the restored ops stay and are not parked under acc_b.
    journal.claim_account(Some("acc_a"))?;
    assert_eq!(journal.pending()?, sealed_pending());
    journal.claim_account(Some("acc_b"))?;
    assert_eq!(journal.pending()?, PendingOps::default());
    Ok(())
}
