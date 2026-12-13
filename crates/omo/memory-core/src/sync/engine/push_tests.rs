use std::cell::{Cell, RefCell};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use super::*;
use crate::sync::engine::{
    adapters::{
        git_sync_repo::{GitSyncRepoOptions, create_git_sync_repo},
        http_transport::SyncHttpError,
    },
    engine::{
        CLIENT_UPDATE_RECHECK_MS, LOCAL_DEBOUNCE_MS, POLL_MS, SyncEngine, should_pull, stream_line,
    },
    journal::SyncJournal,
    ports::{
        AppendRequest, AppendResult, AppendedBatch, BatchPayload, Cancel, Clock, ItemStore,
        PortFuture, PullPage, PulledEntry, RefusalCode, SealedBatch, Sealer, SnapshotRef,
        StreamHandlers, SyncRepo, Transport, Unsubscribe, Verdict, Verifier, WriterLock,
    },
};

struct ManualClock;
impl Clock for ManualClock {
    fn now(&self) -> i64 {
        0
    }
    fn after(&self, _: u64, _: Box<dyn FnOnce()>) -> Cancel {
        Box::new(|| {})
    }
}

/// A clock whose timers fire only when the test releases them, each with the delay it was armed
/// with: deterministic, no sleeps.
/// One armed timer: its callback until it fires or is cancelled.
type ArmedSlot = std::rc::Rc<RefCell<Option<Box<dyn FnOnce()>>>>;

#[derive(Default)]
struct ReleasingClock {
    armed: RefCell<Vec<(u64, ArmedSlot)>>,
}

impl Clock for ReleasingClock {
    fn now(&self) -> i64 {
        0
    }
    fn after(&self, ms: u64, f: Box<dyn FnOnce()>) -> Cancel {
        let slot = std::rc::Rc::new(RefCell::new(Some(f)));
        self.armed.borrow_mut().push((ms, slot.clone()));
        Box::new(move || {
            slot.borrow_mut().take();
        })
    }
}

impl ReleasingClock {
    fn delays(&self) -> Vec<u64> {
        self.armed.borrow().iter().map(|(ms, _)| *ms).collect()
    }
    /// Fires the oldest armed timer, if it is still armed.
    fn release_first(&self) -> bool {
        let slot = self.armed.borrow().first().map(|(_, slot)| slot.clone());
        match slot.and_then(|slot| slot.borrow_mut().take()) {
            Some(f) => {
                f();
                true
            }
            None => false,
        }
    }
    /// Fires the newest armed timer, if it is still armed.
    fn release_last(&self) -> bool {
        let slot = self.armed.borrow().last().map(|(_, slot)| slot.clone());
        let fired = slot.and_then(|slot| slot.borrow_mut().take());
        match fired {
            Some(f) => {
                f();
                true
            }
            None => false,
        }
    }
}

/// An engine on a fresh device, with the given clock in place of the manual one. The returned
/// directory keeps the engine's repository alive, and the store lets a test refuse its loads.
fn engine_with_clock(
    clock: std::rc::Rc<ReleasingClock>,
) -> Result<(SyncEngine, tempfile::TempDir, std::rc::Rc<NoStore>), Box<dyn std::error::Error>> {
    let Device {
        _dir: dir,
        deps,
        store,
        ..
    } = device(0, 64)?;
    let deps = EngineDeps { clock, ..deps };
    Ok((SyncEngine::new(deps), dir, store))
}

struct NoWriter;
impl WriterLock for NoWriter {
    fn with_lock(&self, f: &mut dyn FnMut() -> EngineResult<()>) -> EngineResult<()> {
        f()
    }
}

struct NoVerifier;
impl Verifier for NoVerifier {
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

/// A store that normally loads, but can refuse its next loads like the service's client floor.
#[derive(Default)]
struct NoStore {
    load_failures: Cell<usize>,
}
impl ItemStore for NoStore {
    fn load(&self) -> EngineResult<()> {
        if self.load_failures.get() > 0 {
            self.load_failures.set(self.load_failures.get() - 1);
            return Err(EngineError::Http(SyncHttpError::new(
                "client_update_required",
                426,
                false,
            )));
        }
        Ok(())
    }
    fn peer(&self) -> EngineResult<String> {
        Ok("peer".into())
    }
    fn keys(&self) -> Vec<String> {
        Vec::new()
    }
    fn capture(&self, _: &str, _: Option<&str>) -> EngineResult<Option<Vec<u8>>> {
        Ok(None)
    }
    fn apply(&self, _: &str, _: &[u8]) -> EngineResult<()> {
        Ok(())
    }
    fn render(&self, _: &str, _: Option<&str>) -> EngineResult<Option<String>> {
        Ok(None)
    }
    fn version(&self, _: &str) -> EngineResult<String> {
        Ok(String::new())
    }
    fn mark_materialized(&self, _: &str, _: Option<&str>) -> EngineResult<()> {
        Ok(())
    }
    fn apply_snapshot(&self, _: &BatchPayload) -> EngineResult<()> {
        Ok(())
    }
    fn persist(&self) -> EngineResult<()> {
        Ok(())
    }
}

/// What the push made of the service side, counted: each port call the push issues, and whether
/// the append carried the object inline.
#[derive(Default)]
struct Wire {
    reserves: Cell<usize>,
    uploads: Cell<usize>,
    appends: Cell<usize>,
    inline_appends: Cell<usize>,
}

/// A service that supports inline appends up to `inline_cap` bytes (0: not at all) and always
/// appends the batch at the next sequence.
struct CountingTransport {
    wire: std::rc::Rc<Wire>,
    inline_cap: Cell<usize>,
    heads: Cell<u64>,
}

impl Transport for CountingTransport {
    fn pull(&self, _: u64, _: usize, _: Option<u64>) -> PortFuture<'_, PullPage> {
        Box::pin(async {
            Ok(PullPage {
                snapshot: None,
                entries: Vec::new(),
                head: 0,
                more: false,
            })
        })
    }
    fn download<'a>(&'a self, _: &'a str) -> PortFuture<'a, Vec<u8>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn reserve<'a>(&'a self, _: usize, _: &'a str) -> PortFuture<'a, String> {
        self.wire.reserves.set(self.wire.reserves.get() + 1);
        Box::pin(async { Ok("u1".into()) })
    }
    fn upload<'a>(&'a self, _: &'a str, _: &'a [u8]) -> PortFuture<'a, ()> {
        self.wire.uploads.set(self.wire.uploads.get() + 1);
        Box::pin(async { Ok(()) })
    }
    fn append(&self, request: AppendRequest) -> PortFuture<'_, AppendResult> {
        self.wire.appends.set(self.wire.appends.get() + 1);
        if request.inline.is_some() {
            self.wire
                .inline_appends
                .set(self.wire.inline_appends.get() + 1);
        }
        let seq = self.heads.get() + 1;
        self.heads.set(seq);
        Box::pin(async move { Ok(AppendResult::Ok { seq }) })
    }
    fn inline_bytes(&self) -> usize {
        self.inline_cap.get()
    }
    fn subscribe(&self, _: StreamHandlers) -> Unsubscribe {
        Box::new(|| {})
    }
}

/// A sealer whose batches are `N` bytes of a fixed byte, counting its seals and the own batches
/// the chain was handed.
struct CountingSealer {
    size: usize,
    seals: Cell<usize>,
    appended: RefCell<Vec<AppendedBatch>>,
    /// The links the chain holds, by seq: a seal on a base needs its link, as the real chain does.
    links: RefCell<std::collections::BTreeMap<u64, String>>,
}

impl Sealer for CountingSealer {
    fn seal<'a>(
        &'a self,
        batch_id: &'a str,
        base_seq: u64,
        _: &'a BatchPayload,
    ) -> PortFuture<'a, SealedBatch> {
        self.seals.set(self.seals.get() + 1);
        let bytes = vec![7u8; self.size];
        let verified = base_seq == 0 || self.links.borrow().contains_key(&base_seq);
        Box::pin(async move {
            if !verified {
                return Err(EngineError::Other("unverified_base".into()));
            }
            Ok(SealedBatch {
                bytes,
                epoch: 1,
                link: format!("link-{base_seq}-{batch_id}"),
                record_sig: "sig".into(),
            })
        })
    }
    fn appended(&self, own: AppendedBatch) -> PortFuture<'_, ()> {
        self.links.borrow_mut().insert(own.seq, own.link.clone());
        self.appended.borrow_mut().push(own);
        Box::pin(async { Ok(()) })
    }
}

struct Device {
    /// Keeps the repository directory alive while the journal writes into it.
    _dir: tempfile::TempDir,
    deps: EngineDeps,
    journal: SyncJournal,
    wire: std::rc::Rc<Wire>,
    sealer: std::rc::Rc<CountingSealer>,
    store: std::rc::Rc<NoStore>,
}

fn device(inline_cap: usize, batch_size: usize) -> Result<Device, Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".git"))?;
    let repo = create_git_sync_repo(GitSyncRepoOptions {
        root: repo,
        exec: None,
    });
    let journal = SyncJournal::new(repo.git_dir());
    let wire = std::rc::Rc::new(Wire::default());
    let sealer = std::rc::Rc::new(CountingSealer {
        size: batch_size,
        seals: Cell::new(0),
        appended: RefCell::new(Vec::new()),
        links: RefCell::new(std::collections::BTreeMap::new()),
    });
    let store = std::rc::Rc::new(NoStore::default());
    let deps = EngineDeps {
        on_status_change: None,
        repo: std::rc::Rc::new(repo),
        store: store.clone(),
        transport: std::rc::Rc::new(CountingTransport {
            wire: wire.clone(),
            inline_cap: Cell::new(inline_cap),
            heads: Cell::new(0),
        }),
        verifier: std::rc::Rc::new(NoVerifier),
        sealer: sealer.clone(),
        lock: std::rc::Rc::new(NoWriter),
        clock: std::rc::Rc::new(ManualClock),
        fault: None,
        log: None,
        batch_bytes: None,
        random: {
            let draw: std::rc::Rc<dyn Fn() -> f64> = std::rc::Rc::new(|| 0.0);
            Some(draw)
        },
        freeze: None,
    };
    Ok(Device {
        _dir: dir,
        deps,
        journal,
        wire,
        sealer,
        store,
    })
}

impl Device {
    /// One pending item, as capture would journal it.
    fn pending(&self, key: &str) -> EngineResult<()> {
        self.journal.set_pending(&PendingOps {
            items: vec![WireItem {
                key: key.into(),
                ops: STANDARD.encode([1u8, 2, 3]),
            }],
            outgoing: None,
        })
    }

    fn calls(&self) -> (usize, usize, usize) {
        (
            self.wire.reserves.get(),
            self.wire.uploads.get(),
            self.wire.appends.get(),
        )
    }
}

fn run(device: &Device) -> Result<PushOutcome, Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let local = tokio::task::LocalSet::new();
    Ok(local.block_on(&runtime, push(&device.deps, &device.journal))?)
}

#[test]
fn a_small_batch_on_a_service_that_takes_it_inline_is_one_request()
-> Result<(), Box<dyn std::error::Error>> {
    let device = device(1024, 64)?;
    device.pending("notes.md")?;
    assert_eq!(run(&device)?, PushOutcome::Pushed);
    // One request: no reservation and no upload, the object in the append.
    assert_eq!(device.calls(), (0, 0, 1));
    assert_eq!(device.wire.inline_appends.get(), 1);
    Ok(())
}

#[test]
fn a_service_without_inline_support_still_gets_the_three_step_path()
-> Result<(), Box<dyn std::error::Error>> {
    let device = device(0, 64)?;
    device.pending("notes.md")?;
    assert_eq!(run(&device)?, PushOutcome::Pushed);
    assert_eq!(device.calls(), (1, 1, 1));
    assert_eq!(device.wire.inline_appends.get(), 0);
    Ok(())
}

#[test]
fn a_batch_over_the_inline_bound_goes_through_the_upload_form()
-> Result<(), Box<dyn std::error::Error>> {
    let device = device(128, 256)?;
    device.pending("notes.md")?;
    assert_eq!(run(&device)?, PushOutcome::Pushed);
    assert_eq!(device.calls(), (1, 1, 1));
    assert_eq!(device.wire.inline_appends.get(), 0);
    Ok(())
}

#[test]
fn a_second_push_hands_the_chain_what_it_sent_instead_of_re_sealing()
-> Result<(), Box<dyn std::error::Error>> {
    let device = device(0, 64)?;
    device.pending("first.md")?;
    assert_eq!(run(&device)?, PushOutcome::Pushed);
    assert_eq!(device.sealer.seals.get(), 1);
    let first = device.sealer.appended.borrow().clone();
    assert_eq!(first.len(), 1);
    assert_eq!((first[0].seq, first[0].base_seq, first[0].epoch), (1, 0, 1));
    device.pending("second.md")?;
    assert_eq!(run(&device)?, PushOutcome::Pushed);
    assert_eq!(device.sealer.seals.get(), 2);
    let appended = device.sealer.appended.borrow().clone();
    let second = appended.last().ok_or("no second append")?;
    // The next seal sits on the head the last append reported: the journal applied it.
    assert_eq!((second.seq, second.base_seq), (2, 1));
    assert_eq!(device.journal.state()?.applied, 2);
    Ok(())
}

#[test]
fn a_local_commit_runs_a_cycle_after_the_300_ms_debounce_and_a_second_one_rearms_it()
-> Result<(), Box<dyn std::error::Error>> {
    let clock = std::rc::Rc::new(ReleasingClock::default());
    let (engine, _dir, _store) = engine_with_clock(clock.clone())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async {
        engine.notify_local_commit();
        assert_eq!(clock.delays(), vec![LOCAL_DEBOUNCE_MS]);
        // A second commit inside the window cancels the first timer and arms a fresh one, so the
        // first one can no longer fire.
        engine.notify_local_commit();
        assert_eq!(clock.delays(), vec![LOCAL_DEBOUNCE_MS, LOCAL_DEBOUNCE_MS]);
        assert!(!clock.release_first(), "the superseded timer was cancelled");
        assert!(clock.release_last());
        // The fired debounce requests a cycle on the local set; the report is that cycle's.
        let report = tokio::time::timeout(std::time::Duration::from_secs(10), engine.next_cycle())
            .await
            .map_err(|_| EngineError::Other("the debounce never requested a cycle".into()))??;
        assert!(!report.waiting);
        assert_eq!(engine.cycles_run(), 1);
        Ok::<_, EngineError>(())
    })?;
    Ok(())
}

#[test]
fn a_floored_device_runs_no_cycle_until_the_paced_recheck() -> Result<(), Box<dyn std::error::Error>>
{
    let clock = std::rc::Rc::new(ReleasingClock::default());
    let (engine, _dir, store) = engine_with_clock(clock.clone())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async {
        // The service's client floor (HTTP 426) refuses the cycle.
        store.load_failures.set(1);
        assert!(engine.run_cycle().await.is_err());
        assert_eq!(engine.cycles_run(), 0);
        // The next trigger is the paced recheck, not a cycle on every edit.
        assert_eq!(clock.delays(), vec![CLIENT_UPDATE_RECHECK_MS]);
        engine.notify_local_commit();
        assert!(clock.release_last(), "the debounce fires");
        assert_eq!(engine.cycles_run(), 0, "a floored device starts no cycle");
        // The recheck runs one cycle, which succeeds now that the floor is gone.
        assert!(clock.release_first(), "the recheck fires");
        let report = tokio::time::timeout(std::time::Duration::from_secs(10), engine.next_cycle())
            .await
            .map_err(|_| EngineError::Other("the recheck never requested a cycle".into()))??;
        assert!(!report.waiting);
        assert_eq!(engine.cycles_run(), 1);
        Ok::<_, EngineError>(())
    })?;
    Ok(())
}

#[test]
fn a_refused_stream_says_why_and_that_the_poll_stands_in() {
    // When the update stream is refused, sync keeps checking instead of going quiet, and the
    // reason is logged (#14493).
    assert_eq!(
        stream_line(false, Some("HTTP 429")),
        format!("down (HTTP 429), polling every {} s", POLL_MS / 1000)
    );
    assert_eq!(
        stream_line(false, None),
        format!("down (dropped), polling every {} s", POLL_MS / 1000)
    );
    assert_eq!(stream_line(true, None), "connected");
}

#[test]
fn with_the_stream_up_and_nothing_announced_past_the_applied_cursor_a_cycle_skips_the_pull() {
    // The stream is up, the store is loaded, nothing is journaled and the announced head is not
    // past what this device applied: the push goes out without the pull before it (#14476).
    assert!(!should_pull(true, true, false, 4, 4));
    // A head announced past the applied cursor is pulled.
    assert!(should_pull(true, true, false, 5, 4));
    // A first cycle loads the store and pulls.
    assert!(should_pull(true, false, false, 4, 4));
    // A journaled cycle to resume pulls first.
    assert!(should_pull(true, true, true, 4, 4));
    // While the stream is down the poll pulls.
    assert!(should_pull(false, true, false, 4, 4));
}
