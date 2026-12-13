//! A device for the push and engine tests: a real journal on a temp repository, fake ports that
//! count what the push sends, and a sealer that keeps the links the chain would hold.

use std::cell::{Cell, RefCell};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use super::adapters::git_sync_repo::{GitSyncRepoOptions, create_git_sync_repo};
use super::adapters::http_transport::SyncHttpError;
use super::engine_deps::EngineDeps;
use super::error::{EngineError, EngineResult};
use super::journal::{PendingOps, SyncJournal, WireItem};
use super::ports::{
    AppendRequest, AppendResult, AppendedBatch, BatchPayload, Cancel, Clock, ItemStore, PortFuture,
    PullPage, PulledEntry, RefusalCode, SealedBatch, Sealer, SnapshotRef, StreamHandlers, SyncRepo,
    Transport, Unsubscribe, Verdict, Verifier, WriterLock,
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

pub(super) struct NoWriter;
impl WriterLock for NoWriter {
    fn with_lock(&self, f: &mut dyn FnMut() -> EngineResult<()>) -> EngineResult<()> {
        f()
    }
}

pub(super) struct NoVerifier;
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
pub(super) struct NoStore {
    pub(super) load_failures: Cell<usize>,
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
pub(super) struct Wire {
    pub(super) reserves: Cell<usize>,
    pub(super) uploads: Cell<usize>,
    pub(super) appends: Cell<usize>,
    pub(super) inline_appends: Cell<usize>,
}

/// A service that supports inline appends up to `inline_cap` bytes (0: not at all) and always
/// appends the batch at the next sequence.
pub(super) struct CountingTransport {
    pub(super) wire: std::rc::Rc<Wire>,
    pub(super) inline_cap: Cell<usize>,
    pub(super) heads: Cell<u64>,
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
pub(super) struct CountingSealer {
    pub(super) size: usize,
    pub(super) seals: Cell<usize>,
    pub(super) appended: RefCell<Vec<AppendedBatch>>,
    /// The links the chain holds, by seq: a seal on a base needs its link, as the real chain does.
    pub(super) links: RefCell<std::collections::BTreeMap<u64, String>>,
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

pub(super) struct Device {
    /// Keeps the repository directory alive while the journal writes into it.
    pub(super) _dir: tempfile::TempDir,
    pub(super) deps: EngineDeps,
    pub(super) journal: SyncJournal,
    pub(super) wire: std::rc::Rc<Wire>,
    pub(super) sealer: std::rc::Rc<CountingSealer>,
    pub(super) store: std::rc::Rc<NoStore>,
}

pub(super) fn device(
    inline_cap: usize,
    batch_size: usize,
) -> Result<Device, Box<dyn std::error::Error>> {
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
    pub(super) fn pending(&self, key: &str) -> EngineResult<()> {
        self.journal.set_pending(&PendingOps {
            items: vec![WireItem {
                key: key.into(),
                ops: STANDARD.encode([1u8, 2, 3]),
            }],
            outgoing: None,
        })
    }

    pub(super) fn calls(&self) -> (usize, usize, usize) {
        (
            self.wire.reserves.get(),
            self.wire.uploads.get(),
            self.wire.appends.get(),
        )
    }
}
