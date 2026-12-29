//! Port of senpi `packages/coding-agent/src/utils/path-facts.ts`'s path-identity worker (senpi#7574,
//! ledger row 159).
//!
//! A permission decision used to call `symlink_metadata`/`canonicalize` inline, on whatever thread the
//! host made the decision on. On a mount that does not answer, that froze the host: no other command,
//! monitor or message could be served (senpi#4565).
//!
//! The worker owns every synchronous path probe the permission system makes. A caller hands it a path and
//! receives what the probe saw within a bounded deadline; the caller's own thread performs no filesystem
//! call for a path a tool call supplies. When the worker cannot start, times out on a wedged mount, or
//! dies, the wedged generation is retired so subsequent probes spawn a fresh worker, and the failed probe
//! returns a typed worker-unavailable error (distinct from `ErrorKind::Unsupported`) so every caller fails
//! closed rather than deciding by spelling alone (senpi#7796).
//!
//! senpi dcb20941b3: one permission decision walks the same paths over and over (the read target once per
//! shipped root, the working directory once per request). The walker answers every component check from the
//! filesystem, so [`decide_with_path_facts`] keeps the walks of one decision: a path walked again within that
//! decision is answered from its first walk, and the next decision walks afresh.

use crate::path_identity::CanonicalPath;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// A filesystem identity: `dev:ino` on unix, the volume serial number and the file index on Windows. Where no
/// stable pair exists an identity probe answers `ErrorKind::Unsupported`.
pub type Identity = (u64, u64);

/// Bound on one path probe before the caller fails closed and isolates the wedged worker thread.
const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Marker error carried inside `std::io::Error` when the path-identity worker could not serve a probe
/// (spawn failure, timeout, or worker thread panic). Distinct from a platform's `ErrorKind::Unsupported`.
#[derive(Debug)]
struct WorkerUnavailableError;

impl std::fmt::Display for WorkerUnavailableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the path-identity worker is unavailable")
    }
}

impl std::error::Error for WorkerUnavailableError {}

/// Whether `error` reports that the path-identity worker failed to start, timed out, or died.
/// Callers fail closed when this is true instead of treating it like a platform without file identity.
pub fn is_worker_unavailable(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<WorkerUnavailableError>())
}

fn worker_unavailable(kind: ErrorKind) -> std::io::Error {
    std::io::Error::new(kind, WorkerUnavailableError)
}

/// Preserved I/O error across the worker channel so callers keep the original `raw_os_error` and message.
#[derive(Debug)]
struct ProbeError {
    kind: ErrorKind,
    raw_os_error: Option<i32>,
    message: String,
}

impl ProbeError {
    fn from_io(error: std::io::Error) -> Self {
        Self {
            kind: error.kind(),
            raw_os_error: error.raw_os_error(),
            message: error.to_string(),
        }
    }

    fn into_io(self) -> std::io::Error {
        if let Some(code) = self.raw_os_error {
            std::io::Error::from_raw_os_error(code)
        } else {
            std::io::Error::new(self.kind, self.message)
        }
    }
}

/// What a decision needs to know about one path, gathered off the caller's thread in one round-trip.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PathFacts {
    /// The resolved canonical path, when it resolved.
    pub canonical: Option<PathBuf>,
    /// Whether the volume holding `canonical` folds case, probed on the worker in the same trip.
    pub folds_case: bool,
    /// The path does not exist: a known answer, judged by spelling rather than failed closed.
    pub missing: bool,
    /// The probe could not answer (permission denied, a mount that does not respond, or a broken
    /// worker): the caller fails closed.
    pub unresolved: bool,
}

/// What sits at a path without opening it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    File,
    Directory,
    Missing,
    Other,
}

/// The probe a caller asks the worker for.
#[derive(Debug)]
enum Ask {
    /// `canonicalize` plus case-folding check for the resolved path.
    Facts(PathBuf),
    /// The canonical form of the path a call opens, a missing tail included.
    Canonical(PathBuf),
    /// `stat` identity (follows a final link).
    Stat(String),
    /// `lstat` identity (does not follow a final link).
    Lstat(String),
    /// A directory listing, by entry name.
    Entries(String),
    /// `stat` succeeds: the path exists (following a final link), on every platform.
    Exists(String),
    /// `stat` succeeds and names a regular file.
    IsFile(String),
    /// `lstat` names a symbolic link (a missing path is `false`, not an error).
    IsSymlink(String),
    /// `lstat` succeeds: something, even a dangling link, exists at this name.
    ExistsAtName(String),
    /// `lstat` of a resolved path: file, directory, missing, or something else.
    Kind(String),
}

/// What the worker answers, in the shape of the call the caller made.
#[derive(Debug)]
enum Answer {
    Facts(PathFacts),
    Canonical(Result<CanonicalPath, ProbeError>),
    Identity(Result<Identity, ProbeError>),
    Entries(Result<Vec<String>, ProbeError>),
    /// The yes/no answers: `Err` is a probe that could not answer.
    Flag(Result<bool, ProbeError>),
    /// A resolved path's kind, as the four-way answer the auto paths need.
    Kind(Result<TargetKind, ProbeError>),
}

/// One probe the worker performs.
#[derive(Debug)]
struct Request {
    ask: Ask,
    reply: Sender<Answer>,
}

/// The filesystem operations the worker runs, so a test can drive the same code over injected answers.
pub trait PathProbe: Send + Sync {
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf>;
    fn stat(&self, path: &Path) -> std::io::Result<Identity>;
    fn lstat(&self, path: &Path) -> std::io::Result<Identity>;
    fn entries(&self, path: &Path) -> std::io::Result<Vec<String>>;
    /// Whether the path exists (`stat`, following a final link) without requiring a Unix identity.
    fn exists(&self, path: &Path) -> std::io::Result<bool>;
    /// Whether the path names a regular file (`stat`, following a final link).
    fn is_file(&self, path: &Path) -> std::io::Result<bool>;
    /// Whether the path's own entry is a symbolic link (`lstat`, not its target).
    fn is_symlink(&self, path: &Path) -> std::io::Result<bool>;
    /// What sits at the path (`lstat`, not its target).
    fn kind(&self, path: &Path) -> std::io::Result<TargetKind>;
    /// The path with every link followed, a dangling one too, and a missing tail kept as written.
    fn follow_links(&self, path: &Path) -> std::io::Result<PathBuf>;
}

/// The real probe: `std::fs` only.
pub struct SystemProbe;

impl PathProbe for SystemProbe {
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        std::fs::canonicalize(path)
    }
    fn stat(&self, path: &Path) -> std::io::Result<Identity> {
        maho_core::session_file_identity::path_identity(path, true)
    }
    fn lstat(&self, path: &Path) -> std::io::Result<Identity> {
        maho_core::session_file_identity::path_identity(path, false)
    }
    fn entries(&self, path: &Path) -> std::io::Result<Vec<String>> {
        std::fs::read_dir(path)?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect()
    }
    fn exists(&self, path: &Path) -> std::io::Result<bool> {
        std::fs::metadata(path).map(|_| true)
    }
    fn is_file(&self, path: &Path) -> std::io::Result<bool> {
        std::fs::metadata(path).map(|meta| meta.is_file())
    }
    fn is_symlink(&self, path: &Path) -> std::io::Result<bool> {
        std::fs::symlink_metadata(path).map(|meta| meta.file_type().is_symlink())
    }
    fn kind(&self, path: &Path) -> std::io::Result<TargetKind> {
        std::fs::symlink_metadata(path).map(|meta| {
            if meta.is_file() {
                TargetKind::File
            } else if meta.is_dir() {
                TargetKind::Directory
            } else {
                TargetKind::Other
            }
        })
    }
    fn follow_links(&self, path: &Path) -> std::io::Result<PathBuf> {
        maho_tools::path_utils::realpath_without_open_strict(path)
    }
}

/// Whether the volume holding `path` opens a name under another case: the deepest component whose
/// case can change is looked up under the swapped case and compared by filesystem identity.
pub(crate) fn volume_folds_case_with(probe: &dyn PathProbe, path: &Path) -> bool {
    if cfg!(windows) {
        return true;
    }
    for ancestor in path.ancestors() {
        let (Some(parent), Some(name)) = (ancestor.parent(), ancestor.file_name()) else {
            continue;
        };
        let name = name.to_string_lossy();
        let lower = name.to_lowercase();
        let swapped = if lower == name {
            name.to_uppercase()
        } else {
            lower
        };
        if swapped == name {
            continue;
        }
        let (Ok(identity), Ok(other)) =
            (probe.lstat(ancestor), probe.lstat(&parent.join(&swapped)))
        else {
            return false;
        };
        return identity == other;
    }
    false
}

/// What a probe of `path` answers, over any [`PathProbe`]. This is the whole decision; the worker only
/// decides which thread runs it.
pub fn facts_with(probe: &dyn PathProbe, path: &Path) -> PathFacts {
    match probe.canonicalize(path) {
        Ok(canonical) => {
            let folds_case = volume_folds_case_with(probe, &canonical);
            PathFacts {
                canonical: Some(canonical),
                folds_case,
                missing: false,
                unresolved: false,
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => PathFacts {
            canonical: None,
            folds_case: false,
            missing: true,
            unresolved: false,
        },
        // Any other failure is an unknown identity: the caller fails closed.
        Err(_) => PathFacts {
            canonical: None,
            folds_case: false,
            missing: false,
            unresolved: true,
        },
    }
}

fn answer(probe: &dyn PathProbe, ask: &Ask) -> Answer {
    match ask {
        Ask::Facts(path) => Answer::Facts(facts_with(probe, path)),
        Ask::Canonical(path) => Answer::Canonical(
            crate::path_identity::canonical_path_with(probe, path).map_err(ProbeError::from_io),
        ),
        Ask::Stat(path) => {
            Answer::Identity(probe.stat(Path::new(path)).map_err(ProbeError::from_io))
        }
        Ask::Lstat(path) => {
            Answer::Identity(probe.lstat(Path::new(path)).map_err(ProbeError::from_io))
        }
        Ask::Entries(path) => {
            Answer::Entries(probe.entries(Path::new(path)).map_err(ProbeError::from_io))
        }
        Ask::Exists(path) => {
            Answer::Flag(probe.exists(Path::new(path)).map_err(ProbeError::from_io))
        }
        Ask::IsFile(path) => {
            Answer::Flag(probe.is_file(Path::new(path)).map_err(ProbeError::from_io))
        }
        Ask::IsSymlink(path) => Answer::Flag(match probe.is_symlink(Path::new(path)) {
            Ok(link) => Ok(link),
            // A missing path is not a link: the inline `is_ok_and` probes answered the same.
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(ProbeError::from_io(error)),
        }),
        Ask::ExistsAtName(path) => Answer::Flag(Ok(match probe.is_symlink(Path::new(path)) {
            Ok(_) => true,
            // Only a name nothing holds is absent; any refusal is reported as taken, so the
            // caller checks it as a path and that check asks.
            Err(error) => error.kind() != ErrorKind::NotFound,
        })),
        Ask::Kind(path) => Answer::Kind(match probe.kind(Path::new(path)) {
            Ok(kind) => Ok(kind),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(TargetKind::Missing),
            Err(error) => Err(ProbeError::from_io(error)),
        }),
    }
}

struct WorkerHandle {
    generation: u64,
    sender: Sender<Request>,
}

struct WorkerState {
    next_generation: u64,
    active: Option<WorkerHandle>,
}

/// Manages a lazily spawned worker thread with bounded request waits and generation-based retirement:
/// a timed-out or panicked worker is detached so subsequent probes spawn a fresh thread immediately.
struct PathWorker {
    probe: Arc<dyn PathProbe>,
    timeout: Duration,
    state: Mutex<WorkerState>,
}

impl PathWorker {
    fn new(probe: Arc<dyn PathProbe>, timeout: Duration) -> Self {
        Self {
            probe,
            timeout,
            state: Mutex::new(WorkerState {
                next_generation: 0,
                active: None,
            }),
        }
    }

    fn acquire(&self) -> Option<(u64, Sender<Request>)> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(handle) = &state.active {
            return Some((handle.generation, handle.sender.clone()));
        }
        let (sender, receiver) = channel::<Request>();
        let probe = Arc::clone(&self.probe);
        std::thread::Builder::new()
            .name("maho-path-identity".to_owned())
            .spawn(move || serve(probe.as_ref(), &receiver))
            .ok()?;
        state.next_generation = state.next_generation.wrapping_add(1);
        let generation = state.next_generation;
        state.active = Some(WorkerHandle {
            generation,
            sender: sender.clone(),
        });
        Some((generation, sender))
    }

    fn retire(&self, generation: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state
            .active
            .as_ref()
            .is_some_and(|handle| handle.generation == generation)
        {
            state.active = None;
        }
    }

    fn ask(&self, ask: Ask) -> Result<Answer, ErrorKind> {
        let (generation, sender) = self.acquire().ok_or(ErrorKind::Other)?;
        let (reply, answers) = channel();
        let request = Request { ask, reply };
        let (generation, answers) = match sender.send(request) {
            Ok(()) => (generation, answers),
            Err(send_err) => {
                // The previous worker exited between acquire and send (e.g. panicked): retire it and
                // retry once on a fresh worker.
                self.retire(generation);
                let (fresh_gen, fresh_sender) = self.acquire().ok_or(ErrorKind::Other)?;
                let (fresh_reply, fresh_answers) = channel();
                let retry = Request {
                    ask: send_err.0.ask,
                    reply: fresh_reply,
                };
                fresh_sender.send(retry).map_err(|_| {
                    self.retire(fresh_gen);
                    ErrorKind::Other
                })?;
                (fresh_gen, fresh_answers)
            }
        };
        match answers.recv_timeout(self.timeout) {
            Ok(answer) => Ok(answer),
            Err(RecvTimeoutError::Timeout) => {
                self.retire(generation);
                Err(ErrorKind::TimedOut)
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.retire(generation);
                Err(ErrorKind::Other)
            }
        }
    }
}

static WORKER: OnceLock<PathWorker> = OnceLock::new();

fn global_worker() -> &'static PathWorker {
    WORKER.get_or_init(|| PathWorker::new(Arc::new(SystemProbe), DEFAULT_PROBE_TIMEOUT))
}

fn serve(probe: &dyn PathProbe, receiver: &Receiver<Request>) {
    // The worker runs until the last sender drops (or a panic unwinds the thread and disconnects its
    // channel, causing the caller to fail closed and spawn a fresh worker on the next request).
    for request in receiver {
        let answer = answer(probe, &request.ask);
        // A caller that timed out on this path is gone; the next request is still served.
        let _ = request.reply.send(answer);
    }
}

/// The longest start of an absolute `path` that a system call takes, cut between two names: `stat` of
/// more fails. A climb to the existing ancestors starts here, since for a long quoted text each lookup
/// of more would keep the whole text up to its name. A missing folder is no reason to stop: a file
/// system can answer below a folder it does not list (senpi#9642).
pub fn longest_lookup(path: &Path) -> &Path {
    // The longest path a system call takes holds its ending NUL too: 1024 on macOS, 32767 on Windows,
    // 4096 elsewhere. `OsStr::len` is the stored length, O(1), and never smaller than the unit a
    // platform counts in (bytes on unix, UTF-16 units on Windows).
    let limit = if cfg!(target_os = "macos") {
        1024
    } else if cfg!(windows) {
        32_767
    } else {
        4096
    };
    let mut start = path;
    while start.as_os_str().len() >= limit {
        match start.parent() {
            Some(parent) => start = parent,
            None => break,
        }
    }
    start
}

/// The facts for `path`, probed on the worker thread.
///
/// The caller's thread waits for the answer within a bounded deadline and performs no filesystem call
/// itself. A worker that could not start, timed out, or dropped the request answers `None` and the
/// caller must fail closed.
pub fn path_facts(path: &Path) -> Option<PathFacts> {
    match global_worker().ask(Ask::Facts(path.to_path_buf())).ok()? {
        Answer::Facts(facts) => Some(facts),
        _ => None,
    }
}

/// The canonical form of the absolute path a call opens, walked on the worker thread in one round-trip. Every
/// error, a worker that did not answer included, leaves the opened file unknown and the caller fails closed.
pub fn canonical_path(opened: &Path) -> std::io::Result<CanonicalPath> {
    match global_worker().ask(Ask::Canonical(opened.to_path_buf())) {
        Ok(Answer::Canonical(result)) => result.map_err(ProbeError::into_io),
        Ok(_) => Err(worker_unavailable(ErrorKind::Other)),
        Err(kind) => Err(worker_unavailable(kind)),
    }
}

/// `stat` identity (follows a final link), probed on the worker thread. A worker failure returns a
/// typed worker-unavailable error (checkable via [`is_worker_unavailable`], distinct from platform
/// `ErrorKind::Unsupported`) so callers fail closed.
pub fn stat_identity(path: &str) -> std::io::Result<Identity> {
    match global_worker().ask(Ask::Stat(path.to_owned())) {
        Ok(Answer::Identity(result)) => result.map_err(ProbeError::into_io),
        Ok(_) => Err(worker_unavailable(ErrorKind::Other)),
        Err(kind) => Err(worker_unavailable(kind)),
    }
}

/// `lstat` identity (does not follow a final link), probed on the worker thread.
pub fn lstat_identity(path: &str) -> std::io::Result<Identity> {
    match global_worker().ask(Ask::Lstat(path.to_owned())) {
        Ok(Answer::Identity(result)) => result.map_err(ProbeError::into_io),
        Ok(_) => Err(worker_unavailable(ErrorKind::Other)),
        Err(kind) => Err(worker_unavailable(kind)),
    }
}

/// A directory's entry names, read on the worker thread.
pub fn list_directory(path: &str) -> std::io::Result<Vec<String>> {
    match global_worker().ask(Ask::Entries(path.to_owned())) {
        Ok(Answer::Entries(result)) => result.map_err(ProbeError::into_io),
        Ok(_) => Err(worker_unavailable(ErrorKind::Other)),
        Err(kind) => Err(worker_unavailable(kind)),
    }
}

/// Whether `path` exists (`stat` succeeds), probed on the worker thread on every platform.
pub fn exists(path: &str) -> bool {
    matches!(
        global_worker().ask(Ask::Exists(path.to_owned())),
        Ok(Answer::Flag(Ok(true)))
    )
}

/// Whether `path` is a regular file, probed on the worker thread. A path that cannot be probed is not a
/// file, exactly as the inline `is_ok_and(|meta| meta.is_file())` answered.
pub fn is_file(path: &str) -> bool {
    matches!(
        global_worker().ask(Ask::IsFile(path.to_owned())),
        Ok(Answer::Flag(Ok(true)))
    )
}

/// Whether `path`'s own entry is a symbolic link, probed on the worker thread. A missing path is not a
/// link; a path the worker could not probe answers `true`, so a caller that trusts a root fails closed.
pub fn is_symlink(path: &str) -> bool {
    match global_worker().ask(Ask::IsSymlink(path.to_owned())) {
        Ok(Answer::Flag(Ok(link))) => link,
        _ => true,
    }
}

/// Whether something, even a dangling symlink, exists at `path` itself (git looks at the name), probed
/// on the worker thread. A name the worker could not probe answers `true`, so the caller checks it as a
/// path and that check asks.
pub fn exists_at_name(path: &str) -> bool {
    match global_worker().ask(Ask::ExistsAtName(path.to_owned())) {
        Ok(Answer::Flag(Ok(exists))) => exists,
        _ => true,
    }
}

/// What sits at `path`, probed on the worker thread. A path the worker could not probe is `Other`,
/// exactly as the inline probe answered, so a caller that would approve a file does not.
pub fn kind(path: &str) -> TargetKind {
    match global_worker().ask(Ask::Kind(path.to_owned())) {
        Ok(Answer::Kind(Ok(kind))) => kind,
        _ => TargetKind::Other,
    }
}

thread_local! {
    /// The walks the decision running on this thread already made, by absolute path. `None` outside a
    /// decision. Only the walker of [`crate::external_dir::resolve_without_open`] reads it.
    static DECISION_WALKS: RefCell<Option<HashMap<PathBuf, PathBuf>>> = const { RefCell::new(None) };
}

/// Clears a decision's walks, keeping them for an enclosing decision when this one was nested.
struct DecisionEnd {
    outermost: bool,
}

impl Drop for DecisionEnd {
    fn drop(&mut self) {
        if self.outermost {
            DECISION_WALKS.with_borrow_mut(|walks| *walks = None);
        }
    }
}

/// Runs `decide` as one permission decision: paths its path walks check again are answered from the
/// decision's first walk, and the next decision walks afresh (senpi dcb20941b3). A nested decision shares
/// the enclosing decision's walks. Nothing is kept once `decide` returns or unwinds.
pub fn decide_with_path_facts<T>(decide: impl FnOnce() -> T) -> T {
    let outermost = DECISION_WALKS.with_borrow_mut(|walks| {
        let starting = walks.is_none();
        if starting {
            *walks = Some(HashMap::new());
        }
        starting
    });
    let _end = DecisionEnd { outermost };
    decide()
}

thread_local! {
    /// The working directory of the session whose call is being decided. One process hosts sessions on several drives.
    static SESSION_CWD: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Restores the enclosing decision's working directory, also when a decision unwinds.
struct SessionCwdEnd(Option<PathBuf>);

impl Drop for SessionCwdEnd {
    fn drop(&mut self) {
        SESSION_CWD.set(self.0.take());
    }
}

/// Runs `decide` for a session working in `cwd`, so a Windows path without a drive is read on that session's drive.
pub(crate) fn decide_in<T>(cwd: Option<&Path>, decide: impl FnOnce() -> T) -> T {
    let _end = SessionCwdEnd(SESSION_CWD.replace(cwd.map(Path::to_path_buf)));
    decide()
}

/// The deciding session's working directory, else the process's own.
pub(crate) fn session_cwd() -> std::io::Result<PathBuf> {
    SESSION_CWD
        .with_borrow(Clone::clone)
        .map_or_else(std::env::current_dir, Ok)
}

/// The walk of `absolute_path`, answered from the walk of an earlier call within the same decision when
/// there was one, and remembered for the decision's later calls (senpi dcb20941b3).
pub(crate) fn remember_walk(absolute_path: &Path, walk: impl FnOnce() -> PathBuf) -> PathBuf {
    if let Some(resolution) = DECISION_WALKS.with_borrow(|walks| {
        walks
            .as_ref()
            .and_then(|walks| walks.get(absolute_path).cloned())
    }) {
        return resolution;
    }
    let resolution = walk();
    DECISION_WALKS.with_borrow_mut(|walks| {
        if let Some(walks) = walks {
            walks.insert(absolute_path.to_path_buf(), resolution.clone());
        }
    });
    resolution
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Condvar;

    /// A probe with scripted answers, so the decision code runs without touching the filesystem.
    struct Scripted {
        canonical: BTreeMap<PathBuf, Result<PathBuf, ErrorKind>>,
        names: BTreeMap<PathBuf, Vec<String>>,
        /// Where a path leads once its links are followed; any other path leads to itself.
        links: BTreeMap<PathBuf, PathBuf>,
        stat_unsupported: bool,
    }

    impl Scripted {
        fn new(
            canonical: BTreeMap<PathBuf, Result<PathBuf, ErrorKind>>,
            names: BTreeMap<PathBuf, Vec<String>>,
        ) -> Self {
            Self {
                canonical,
                names,
                links: BTreeMap::new(),
                stat_unsupported: false,
            }
        }
    }

    impl PathProbe for Scripted {
        fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
            match self.canonical.get(path) {
                Some(Ok(canonical)) => Ok(canonical.clone()),
                Some(Err(kind)) => Err(std::io::Error::new(*kind, "scripted")),
                None => Err(std::io::Error::new(ErrorKind::NotFound, "scripted")),
            }
        }
        fn stat(&self, _: &Path) -> std::io::Result<Identity> {
            if self.stat_unsupported {
                Err(std::io::Error::new(
                    ErrorKind::Unsupported,
                    "no file identity on this platform",
                ))
            } else {
                Ok((1, 2))
            }
        }
        fn lstat(&self, _: &Path) -> std::io::Result<Identity> {
            if self.stat_unsupported {
                Err(std::io::Error::new(
                    ErrorKind::Unsupported,
                    "no file identity on this platform",
                ))
            } else {
                Ok((3, 4))
            }
        }
        fn entries(&self, path: &Path) -> std::io::Result<Vec<String>> {
            self.names
                .get(path)
                .cloned()
                .ok_or_else(|| std::io::Error::new(ErrorKind::NotFound, "scripted"))
        }
        fn exists(&self, path: &Path) -> std::io::Result<bool> {
            if self.names.contains_key(path) || self.canonical.get(path).is_some_and(Result::is_ok)
            {
                Ok(true)
            } else {
                Err(std::io::Error::new(ErrorKind::NotFound, "scripted"))
            }
        }
        fn is_file(&self, path: &Path) -> std::io::Result<bool> {
            Ok(self.names.contains_key(path))
        }
        fn is_symlink(&self, path: &Path) -> std::io::Result<bool> {
            self.names
                .get(path)
                .map(|_| false)
                .ok_or_else(|| std::io::Error::new(ErrorKind::NotFound, "scripted"))
        }
        fn kind(&self, path: &Path) -> std::io::Result<TargetKind> {
            Ok(if self.names.contains_key(path) {
                TargetKind::Directory
            } else {
                TargetKind::Missing
            })
        }
        fn follow_links(&self, path: &Path) -> std::io::Result<PathBuf> {
            Ok(self
                .links
                .get(path)
                .cloned()
                .unwrap_or_else(|| path.to_path_buf()))
        }
    }

    /// senpi#7574: a path that resolves answers its canonical path and case folding; a missing path
    /// is a known answer, not an unresolved probe; any other failure is unresolved so callers fail closed.
    #[test]
    fn facts_answer_canonical_missing_and_unresolved_distinctly() {
        let present = PathBuf::from("/mnt/present.txt");
        let denied = PathBuf::from("/mnt/denied.txt");
        let absent = PathBuf::from("/mnt/absent.txt");
        let probe = Scripted::new(
            BTreeMap::from([
                (present.clone(), Ok(PathBuf::from("/mnt/real.txt"))),
                (denied.clone(), Err(ErrorKind::PermissionDenied)),
            ]),
            BTreeMap::new(),
        );

        let facts = facts_with(&probe, &present);
        assert_eq!(facts.canonical.as_deref(), Some(Path::new("/mnt/real.txt")));
        assert!(!facts.missing && !facts.unresolved);

        let facts = facts_with(&probe, &absent);
        assert!(facts.missing, "{facts:?}");
        assert!(!facts.unresolved, "a missing path is a known answer");

        let facts = facts_with(&probe, &denied);
        assert!(facts.unresolved, "{facts:?}");
        assert!(!facts.missing);
    }

    /// A scripted probe answers every ask shape the worker serves, including `Exists` on a platform
    /// whose `stat` identity returns `ErrorKind::Unsupported`.
    #[test]
    fn every_ask_shape_is_answered_over_the_same_probe() {
        let dir = PathBuf::from("/mnt/dir");
        let probe = Scripted::new(
            BTreeMap::from([(dir.clone(), Ok(dir.clone()))]),
            BTreeMap::from([(dir.clone(), vec!["a".to_owned(), "b".to_owned()])]),
        );
        assert!(matches!(
            answer(&probe, &Ask::Facts(dir.clone())),
            Answer::Facts(_)
        ));
        assert!(matches!(
            answer(&probe, &Ask::Stat("/mnt/x".into())),
            Answer::Identity(Ok((1, 2)))
        ));
        assert!(matches!(
            answer(&probe, &Ask::Lstat("/mnt/x".into())),
            Answer::Identity(Ok((3, 4)))
        ));
        assert!(matches!(
            answer(&probe, &Ask::Entries(dir.to_string_lossy().into_owned())),
            Answer::Entries(Ok(names)) if names == ["a", "b"]
        ));

        let mut windows_like = Scripted::new(
            BTreeMap::from([(dir.clone(), Ok(dir.clone()))]),
            BTreeMap::new(),
        );
        windows_like.stat_unsupported = true;
        assert!(matches!(
            answer(
                &windows_like,
                &Ask::Exists(dir.to_string_lossy().into_owned())
            ),
            Answer::Flag(Ok(true))
        ));
    }

    /// The canonical form is read over the probe alone: no link of these names exists outside the script.
    #[test]
    fn a_canonical_form_follows_the_links_its_probe_reports() {
        let real = PathBuf::from("/vol/real");
        let mut probe = Scripted::new(
            BTreeMap::from([
                (PathBuf::from("/mnt/real"), Ok(real.clone())),
                (real.clone(), Ok(real)),
            ]),
            BTreeMap::new(),
        );
        probe.links = BTreeMap::from([(
            PathBuf::from("/mnt/link/new.txt"),
            PathBuf::from("/mnt/real/new.txt"),
        )]);
        let form = |path: &str| match answer(&probe, &Ask::Canonical(PathBuf::from(path))) {
            Answer::Canonical(Ok(form)) => form,
            other => panic!("{path}: {other:?}"),
        };
        assert_eq!(form("/mnt/link/new.txt"), form("/vol/real/new.txt"));
        assert_ne!(form("/mnt/link/new.txt"), form("/vol/real/other.txt"));
    }

    /// Worker-unavailable errors carry a dedicated marker distinct from platform `Unsupported`, and
    /// real probe errors preserve their `raw_os_error`.
    #[test]
    fn worker_unavailable_is_distinct_from_unsupported_and_probe_errors_keep_raw_os_error() {
        let timed_out = worker_unavailable(ErrorKind::TimedOut);
        assert_eq!(timed_out.kind(), ErrorKind::TimedOut);
        assert!(is_worker_unavailable(&timed_out));

        let died = worker_unavailable(ErrorKind::Other);
        assert_eq!(died.kind(), ErrorKind::Other);
        assert!(is_worker_unavailable(&died));

        let unsupported = std::io::Error::new(ErrorKind::Unsupported, "no file identity");
        assert!(!is_worker_unavailable(&unsupported));

        let raw = std::io::Error::from_raw_os_error(2);
        let round_trip = ProbeError::from_io(raw).into_io();
        assert_eq!(round_trip.raw_os_error(), Some(2));
        assert!(!is_worker_unavailable(&round_trip));
    }

    /// A probe that hangs on an unresponsive mount times out rather than freezing the caller, and
    /// retires the wedged worker generation so the next probe spawns a fresh worker and succeeds.
    #[test]
    fn slow_probe_times_out_and_isolates_wedged_worker_so_next_probe_succeeds() {
        struct BlockingProbe {
            gate: Arc<(Mutex<bool>, Condvar)>,
        }
        impl PathProbe for BlockingProbe {
            fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
                if path == Path::new("/mnt/hung") {
                    let (lock, cvar) = &*self.gate;
                    let guard = lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let _guard = cvar
                        .wait_while(guard, |released| !*released)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                Ok(path.to_path_buf())
            }
            fn stat(&self, _: &Path) -> std::io::Result<Identity> {
                Ok((1, 2))
            }
            fn lstat(&self, _: &Path) -> std::io::Result<Identity> {
                Ok((1, 2))
            }
            fn entries(&self, _: &Path) -> std::io::Result<Vec<String>> {
                Ok(Vec::new())
            }
            fn exists(&self, _: &Path) -> std::io::Result<bool> {
                Ok(true)
            }
            fn is_file(&self, _: &Path) -> std::io::Result<bool> {
                Ok(false)
            }
            fn is_symlink(&self, _: &Path) -> std::io::Result<bool> {
                Ok(false)
            }
            fn kind(&self, _: &Path) -> std::io::Result<TargetKind> {
                Ok(TargetKind::File)
            }
            fn follow_links(&self, path: &Path) -> std::io::Result<PathBuf> {
                Ok(path.to_path_buf())
            }
        }
        struct ReleaseOnDrop(Arc<(Mutex<bool>, Condvar)>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let (lock, cvar) = &*self.0;
                *lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                cvar.notify_all();
            }
        }

        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let _release = ReleaseOnDrop(Arc::clone(&gate));
        let worker = PathWorker::new(
            Arc::new(BlockingProbe {
                gate: Arc::clone(&gate),
            }),
            Duration::from_millis(50),
        );

        let hung = worker.ask(Ask::Facts(PathBuf::from("/mnt/hung")));
        assert_eq!(hung.unwrap_err(), ErrorKind::TimedOut);

        // Even while the wedged generation is still blocked inside the gate, the next call spawns a
        // fresh worker and completes within its own budget.
        let ok = worker
            .ask(Ask::Facts(PathBuf::from("/mnt/ok")))
            .expect("fresh worker answers healthy path");
        assert!(matches!(
            ok,
            Answer::Facts(facts) if facts.canonical.as_deref() == Some(Path::new("/mnt/ok"))
        ));
    }

    /// A worker thread that panics fails the in-flight probe closed and recovers on the next probe.
    #[test]
    fn panicking_probe_fails_closed_and_recovers_on_next_call() {
        struct PanickingProbe;
        impl PathProbe for PanickingProbe {
            fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
                if path == Path::new("/mnt/panic") {
                    panic!("simulated probe panic");
                }
                Ok(path.to_path_buf())
            }
            fn stat(&self, _: &Path) -> std::io::Result<Identity> {
                Ok((1, 2))
            }
            fn lstat(&self, _: &Path) -> std::io::Result<Identity> {
                Ok((1, 2))
            }
            fn entries(&self, _: &Path) -> std::io::Result<Vec<String>> {
                Ok(Vec::new())
            }
            fn exists(&self, _: &Path) -> std::io::Result<bool> {
                Ok(true)
            }
            fn is_file(&self, _: &Path) -> std::io::Result<bool> {
                Ok(false)
            }
            fn is_symlink(&self, _: &Path) -> std::io::Result<bool> {
                Ok(false)
            }
            fn kind(&self, _: &Path) -> std::io::Result<TargetKind> {
                Ok(TargetKind::File)
            }
            fn follow_links(&self, path: &Path) -> std::io::Result<PathBuf> {
                Ok(path.to_path_buf())
            }
        }

        // The panic hook prints a captured backtrace (RUST_BACKTRACE=1 on CI) before unwinding drops the
        // reply sender, which can take longer than a second. The bound only guards against a hang, so it
        // is wide enough that the disconnect always arrives first.
        let worker = PathWorker::new(Arc::new(PanickingProbe), Duration::from_secs(30));
        let crashed = worker.ask(Ask::Facts(PathBuf::from("/mnt/panic")));
        assert_eq!(crashed.unwrap_err(), ErrorKind::Other);

        let recovered = worker
            .ask(Ask::Facts(PathBuf::from("/mnt/ok")))
            .expect("next call spawns a fresh worker");
        assert!(matches!(
            recovered,
            Answer::Facts(facts) if facts.canonical.as_deref() == Some(Path::new("/mnt/ok"))
        ));
    }

    /// senpi#7574: the worker answers over real paths, and identity probes agree with the inline calls
    /// they replace.
    #[test]
    fn the_worker_answers_real_paths_like_the_inline_probes_did() {
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("present.txt");
        std::fs::write(&file, "x").expect("write");

        let facts = path_facts(&file).expect("worker answers");
        assert!(!facts.unresolved && !facts.missing);
        assert_eq!(
            facts.canonical.as_deref(),
            Some(std::fs::canonicalize(&file).expect("canonical").as_path())
        );

        let absent = dir.path().join("absent.txt");
        let missing = path_facts(&absent).expect("worker answers");
        assert!(missing.missing && !missing.unresolved);

        let path = file.to_string_lossy().into_owned();
        assert!(exists(&path));
        assert!(!exists(&absent.to_string_lossy()));
        assert!(is_file(&path));
        assert_eq!(kind(&path), TargetKind::File);

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                stat_identity(&path).expect("identity"),
                std::fs::metadata(&file)
                    .map(|meta| (meta.dev(), meta.ino()))
                    .expect("stat")
            );
            assert_eq!(
                lstat_identity(&path).expect("identity"),
                std::fs::symlink_metadata(&file)
                    .map(|meta| (meta.dev(), meta.ino()))
                    .expect("lstat")
            );
        }
        assert_eq!(
            list_directory(&dir.path().to_string_lossy()).expect("entries"),
            ["present.txt"]
        );
    }

    /// A scratch tree with `real/file.txt` and the link `link -> real`; the root is canonical so answers
    /// compare directly on every platform (a macOS temp dir sits behind `/var -> /private/var`).
    #[cfg(unix)]
    fn tree() -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("tree");
        let base = root.path().canonicalize().expect("canonical tree");
        std::fs::create_dir_all(base.join("real")).expect("real");
        std::fs::write(base.join("real/file.txt"), "x").expect("file");
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).expect("link");
        root
    }

    /// senpi dcb20941b3: a repeated walk within one decision answers from the decision's first walk, while
    /// the next decision walks the link anew. Ported from the TS `PathFacts across one decision's rounds`
    /// case "walks again in the next decision, so a link re-pointed between decisions is followed"; the fork
    /// runs one round per decision, so the walk looks the link up where TS reads it from fetched facts.
    #[cfg(unix)]
    #[test]
    fn walks_again_in_the_next_decision_so_a_link_re_pointed_between_decisions_is_followed() {
        use crate::external_dir::resolve_without_open;

        // Given a decision that followed a link
        let root = tree();
        let base = root.path().canonicalize().expect("canonical tree");
        std::fs::create_dir_all(base.join("other")).expect("other");
        let through_link = base.join("link/file.txt");
        let walk = || resolve_without_open(&through_link);
        let first = decide_with_path_facts(walk);

        // When the link is re-pointed and the next decision walks it
        std::fs::remove_file(base.join("link")).expect("unlink");
        std::os::unix::fs::symlink(base.join("other"), base.join("link")).expect("relink");
        let next = decide_with_path_facts(walk);

        // Then that decision follows the new target
        assert_eq!(
            [first, next],
            [base.join("real/file.txt"), base.join("other/file.txt")]
        );
    }

    /// senpi dcb20941b3: within one decision the same path is not walked again, so every walk of the
    /// decision answers the same target. Re-pointing the link between two walks of one decision makes the
    /// reuse visible, since a second walk of the filesystem would answer the new target.
    #[cfg(unix)]
    #[test]
    fn reuses_a_walk_within_one_decision_and_drops_it_afterwards() {
        use crate::external_dir::resolve_without_open;

        let root = tree();
        let base = root.path().canonicalize().expect("canonical tree");
        std::fs::create_dir_all(base.join("other")).expect("other");
        let through_link = base.join("link/file.txt");
        let walk = || resolve_without_open(&through_link);

        let (first, second) = decide_with_path_facts(|| {
            let first = walk();
            std::fs::remove_file(base.join("link")).expect("unlink");
            std::os::unix::fs::symlink(base.join("other"), base.join("link")).expect("relink");
            (first, walk())
        });
        let after = decide_with_path_facts(walk);

        assert_eq!(
            [first, second, after],
            [
                base.join("real/file.txt"),
                base.join("real/file.txt"),
                base.join("other/file.txt"),
            ]
        );
    }

    // Not ported from `PathFacts across one decision's rounds`: "never repeats a walk that read a fact not
    // fetched yet" (no walk ends on a guess: the fork probes the filesystem in one bounded call per path),
    // "walks again when the automount view refuses a component" and "never answers from a walk whose fact was
    // fetched again since" (the fork's permission walk consults no automount view and fetches no facts),
    // "computes a value once per decision" (`bundled_resource_roots` runs once per read parse already).
    // Not ported from `realpathWithoutOpen`: "asks the io to refuse each component before probing it" (the
    // fork's permission walk has no injectable io and no automount refusal).
}
