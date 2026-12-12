use super::*;
use crate::sync::engine::ports::*;

struct Never;
impl Transport for Never {
    fn pull(&self, _: u64, _: usize, _: Option<u64>) -> PortFuture<'_, PullPage> {
        Box::pin(async { Err(EngineError::Network) })
    }
    fn download<'a>(&'a self, _: &'a str) -> PortFuture<'a, Vec<u8>> {
        Box::pin(async { Err(EngineError::Network) })
    }
    fn reserve<'a>(&'a self, _: usize, _: &'a str) -> PortFuture<'a, String> {
        Box::pin(async { Err(EngineError::Network) })
    }
    fn upload<'a>(&'a self, _: &'a str, _: &'a [u8]) -> PortFuture<'a, ()> {
        Box::pin(async { Err(EngineError::Network) })
    }
    fn append(&self, _: AppendRequest) -> PortFuture<'_, AppendResult> {
        Box::pin(async { Err(EngineError::Network) })
    }
    fn subscribe(&self, _: StreamHandlers) -> Unsubscribe {
        Box::new(|| {})
    }
}
impl Verifier for Never {
    fn verify_entry<'a>(&'a self, _: &'a PulledEntry, _: &'a [u8]) -> PortFuture<'a, Verdict> {
        Box::pin(async { Ok(Verdict::Refused(RefusalCode::Malformed)) })
    }
    fn verify_snapshot<'a>(
        &'a self,
        _: &'a SnapshotRef,
        _: &'a [Vec<u8>],
    ) -> PortFuture<'a, Verdict> {
        Box::pin(async { Ok(Verdict::Refused(RefusalCode::Malformed)) })
    }
}
impl Sealer for Never {
    fn seal<'a>(&'a self, _: &'a str, _: u64, _: &'a BatchPayload) -> PortFuture<'a, SealedBatch> {
        Box::pin(async { Err(EngineError::Network) })
    }
}

fn options(dir: &std::path::Path) -> OpenDeviceSyncOptions {
    let never = Rc::new(Never);
    OpenDeviceSyncOptions {
        on_status_change: None,
        repo_dir: dir.join("repo"),
        state_dir: dir.join("state"),
        locks_dir: dir.join("locks"),
        session: SyncSession {
            transport: never.clone(),
            verifier: never.clone(),
            sealer: never,
            account: None,
            freeze: None,
        },
        machine_id: Some("fixed".into()),
        log: None,
    }
}

#[test]
fn an_account_switch_sets_the_sealed_outgoing_batch_aside_and_a_switch_back_restores_it()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::sync::engine::journal::{
        OutgoingBatch, OutgoingStage, PendingOps, SyncJournal, WireItem,
    };
    let dir = tempfile::tempdir()?;
    std::fs::create_dir_all(dir.path().join("repo/.git"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let sealed = PendingOps {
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
    };
    let journal = SyncJournal::new(&dir.path().join("repo/.git"));
    {
        let mut a = options(dir.path());
        a.session.account = Some("acc_a".into());
        let device = open_device_sync(a)?.ok_or("lease")?;
        device.engine.journal().set_pending(&sealed)?;
        runtime.block_on(device.close())?;
    }
    {
        let mut b = options(dir.path());
        b.session.account = Some("acc_b".into());
        let device = open_device_sync(b)?.ok_or("lease")?;
        assert_eq!(
            device.engine.journal().state()?.account.as_deref(),
            Some("acc_b")
        );
        assert_eq!(device.engine.journal().pending()?, PendingOps::default());
        assert!(
            parked_pending(&journal) > 0,
            "the sealed batch is set aside"
        );
        runtime.block_on(device.close())?;
    }
    {
        let mut a = options(dir.path());
        a.session.account = Some("acc_a".into());
        let device = open_device_sync(a)?.ok_or("lease")?;
        assert_eq!(device.engine.journal().pending()?, sealed);
        assert_eq!(parked_pending(&journal), 0, "the parked copy is restored");
        runtime.block_on(device.close())?;
    }
    Ok(())
}

fn parked_pending(journal: &crate::sync::engine::journal::SyncJournal) -> usize {
    crate::fs::resilient::read_dir_names(&journal.dir)
        .map(|names| {
            names
                .iter()
                .filter(|name| name.starts_with("pending.account-"))
                .count()
        })
        .unwrap_or(0)
}

#[test]
fn a_second_open_is_refused_until_the_first_closes_and_close_is_idempotent()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    std::fs::create_dir_all(dir.path().join("repo/.git"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let first = open_device_sync(options(dir.path()))?.ok_or("first open should lease")?;
    assert!(open_device_sync(options(dir.path()))?.is_none());
    assert_eq!(first.status()?, EngineStatus::NeverSynced);
    runtime.block_on(first.close())?;
    runtime.block_on(first.close())?;
    let again = open_device_sync(options(dir.path()))?.ok_or("lease should be free after close")?;
    runtime.block_on(again.close())?;
    Ok(())
}

#[test]
fn offline_status_threshold_notifications_and_stop() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    let output = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .output()?;
    assert!(output.status.success());
    let notices = Rc::new(Cell::new(0));
    let n = notices.clone();
    let mut opts = options(dir.path());
    opts.on_status_change = Some(Rc::new(move || n.set(n.get() + 1)));
    let device = open_device_sync(opts)?.ok_or("lease")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    runtime.block_on(async {
        for attempt in 1..=3 {
            assert!(device.engine.run_cycle().await.is_err());
            if attempt < 3 {
                assert_eq!(device.status()?, EngineStatus::NeverSynced);
            } else {
                assert!(matches!(
                    device.status()?,
                    EngineStatus::Failing { attempts: 3, .. }
                ));
            }
        }
        assert_eq!(notices.get(), 1);
        assert!(device.engine.run_cycle().await.is_err());
        assert_eq!(notices.get(), 1);
        device.close().await?;
        assert!(device.engine.run_cycle().await?.waiting);
        Ok::<_, EngineError>(())
    })?;
    Ok(())
}
