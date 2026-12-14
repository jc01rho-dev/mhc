//! Port of senpi `packages/coding-agent/src/utils/path-facts.ts`'s path-identity worker (senpi#7574).
//!
//! A permission decision used to call `symlink_metadata`/`canonicalize` inline, on whatever thread the
//! host made the decision on. On a mount that does not answer, that froze the host: no other command,
//! monitor or message could be served (senpi#4565).
//!
//! The worker owns every synchronous path probe. A caller hands it a path and receives what the probe
//! saw; the caller's own thread performs no filesystem call for a path a tool call supplies. A probe
//! whose worker never started answers `None`, and every caller fails closed (a deny) rather than
//! deciding by spelling alone (senpi#7796).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// How long a caller waits for one path probe before failing closed. A wedged mount must not block
/// the host forever (senpi#7574 / review: the worker can hang in canonicalize).
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// What a decision needs to know about one path, gathered off the caller's thread.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PathFacts {
    /// The canonical identity (`dev:ino` on unix, the canonical path elsewhere), when it resolved.
    pub identity: Option<String>,
    /// The resolved canonical path, when it resolved.
    pub canonical: Option<PathBuf>,
    /// Whether the volume holding the path folds case (NTFS/HFS+/default macOS). Computed on the worker.
    pub folds_case: bool,
    /// The probe could not answer (permission denied, a mount that does not respond, a timeout, or a
    /// broken worker): the caller fails closed.
    pub unresolved: bool,
}

/// One probe the worker performs.
#[derive(Debug)]
struct Request {
    path: PathBuf,
    reply: Sender<PathFacts>,
}

#[derive(Default)]
struct WorkerState {
    sender: Option<Sender<Request>>,
    generation: u64,
}

static WORKER: OnceLock<Mutex<WorkerState>> = OnceLock::new();

fn worker_state() -> &'static Mutex<WorkerState> {
    WORKER.get_or_init(|| Mutex::new(WorkerState::default()))
}

fn spawn_worker() -> Option<(Sender<Request>, u64)> {
    let mut state = worker_state().lock().ok()?;
    if let Some(sender) = state.sender.clone() {
        return Some((sender, state.generation));
    }
    let (sender, receiver) = channel::<Request>();
    std::thread::Builder::new()
        .name("maho-path-identity".to_owned())
        .spawn(move || serve(&receiver))
        .ok()?;
    state.generation = state.generation.saturating_add(1);
    state.sender = Some(sender.clone());
    Some((sender, state.generation))
}

fn mark_wedged(generation: u64) {
    if let Ok(mut state) = worker_state().lock() {
        if state.generation == generation {
            // Drop the sender so the wedged worker's receiver closes once its blocked probe returns.
            state.sender = None;
        }
    }
}

fn serve(receiver: &Receiver<Request>) {
    // The worker runs until the last sender drops; it never exits mid-request.
    for request in receiver {
        let facts = probe(&request.path);
        // A caller that gave up on this path is gone; the next request is still served.
        let _ = request.reply.send(facts);
    }
}

fn probe(path: &Path) -> PathFacts {
    match std::fs::canonicalize(path) {
        Ok(canonical) => PathFacts {
            identity: Some(identity_of(&canonical)),
            folds_case: volume_folds_case(&canonical),
            canonical: Some(canonical),
            unresolved: false,
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => PathFacts {
            identity: None,
            canonical: None,
            folds_case: false,
            unresolved: false,
        },
        // Any other failure is an unknown identity: the caller fails closed.
        Err(_) => PathFacts {
            identity: None,
            canonical: None,
            folds_case: false,
            unresolved: true,
        },
    }
}

#[cfg(unix)]
fn identity_of(canonical: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(canonical) {
        Ok(meta) => format!("{}:{}", meta.dev(), meta.ino()),
        Err(_) => canonical.to_string_lossy().into_owned(),
    }
}

#[cfg(not(unix))]
fn identity_of(canonical: &Path) -> String {
    canonical.to_string_lossy().into_owned()
}

/// Whether the volume holding `path` opens a name under another case. Computed on the worker thread
/// so no caller-side probe touches the filesystem.
fn volume_folds_case(path: &Path) -> bool {
    #[cfg(windows)]
    {
        let _ = path;
        return true;
    }
    #[cfg(not(windows))]
    {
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
            let (Ok(identity), Ok(other)) = (
                lstat_identity(&ancestor.to_string_lossy()),
                lstat_identity(&parent.join(&swapped).to_string_lossy()),
            ) else {
                return false;
            };
            return identity == other;
        }
        false
    }
}

fn lstat_identity(path: &str) -> std::io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(path)?;
        Ok((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no inode identity",
        ))
    }
}

/// Wait for one probe answer, failing closed when the worker is wedged or gone.
fn recv_or_unresolved(
    answers: Receiver<PathFacts>,
    timeout: Duration,
    generation: u64,
) -> Option<PathFacts> {
    match answers.recv_timeout(timeout) {
        Ok(facts) => Some(facts),
        Err(RecvTimeoutError::Timeout) => {
            // The probe is stuck (a mount that does not answer). Mark the worker wedged so the next
            // caller spawns a fresh one, and fail closed for this path.
            mark_wedged(generation);
            Some(PathFacts {
                unresolved: true,
                ..PathFacts::default()
            })
        }
        Err(RecvTimeoutError::Disconnected) => Some(PathFacts {
            unresolved: true,
            ..PathFacts::default()
        }),
    }
}

/// The facts for `path`, probed on the worker thread.
///
/// The caller's thread waits for the answer but performs no filesystem call itself. A worker that never
/// started, or one that dropped the request, answers `None` and the caller must fail closed. A probe
/// that does not answer within the bound fails closed and the wedged worker is replaced.
pub fn path_facts(path: &Path) -> Option<PathFacts> {
    let (sender, generation) = spawn_worker()?;
    let (reply, answers) = channel();
    let request = Request {
        path: path.to_path_buf(),
        reply,
    };
    sender.send(request).ok()?;
    recv_or_unresolved(answers, PROBE_TIMEOUT, generation)
}

/// The facts for many paths, keyed by the path as given. Each probe is bounded independently; a wedged
/// probe fails closed for that path and a fresh worker serves the next one.
pub fn path_facts_for<'a>(
    paths: impl IntoIterator<Item = &'a Path>,
) -> BTreeMap<PathBuf, Option<PathFacts>> {
    paths
        .into_iter()
        .map(|path| (path.to_path_buf(), path_facts(path)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// senpi#7574: a path that exists answers its identity; a missing path answers "no identity" and is
    /// not mistaken for an unresolved probe.
    #[test]
    fn an_existing_path_answers_its_identity_and_a_missing_one_is_not_unresolved() {
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("present.txt");
        std::fs::write(&file, "x").expect("write");

        let present = path_facts(&file).expect("worker answers");
        assert!(!present.unresolved);
        assert!(present.identity.is_some(), "{present:?}");
        assert_eq!(
            present.canonical.as_deref(),
            Some(std::fs::canonicalize(&file).expect("canonical").as_path())
        );

        let missing = path_facts(&dir.path().join("absent.txt")).expect("worker answers");
        assert!(!missing.unresolved, "a missing path is a known answer");
        assert!(missing.identity.is_none());
        assert!(missing.canonical.is_none());
    }

    /// The worker answers many paths without the caller probing any of them.
    #[test]
    fn a_batch_is_probed_once_per_path() {
        let dir = tempfile::tempdir().expect("dir");
        let first = dir.path().join("a.txt");
        let second = dir.path().join("b.txt");
        std::fs::write(&first, "x").expect("write");
        std::fs::write(&second, "y").expect("write");
        let facts = path_facts_for([first.as_path(), second.as_path()]);
        assert_eq!(facts.len(), 2);
        assert!(
            facts
                .values()
                .all(|facts| facts.as_ref().is_some_and(|f| !f.unresolved))
        );
    }

    /// A probe that never answers must not block the caller: the bound expires and the answer is a
    /// fail-closed "unresolved" fact. No sleep: the sender is never written to, so the timeout is the
    /// only thing that resolves the wait.
    #[test]
    fn a_wedged_probe_fails_closed_instead_of_blocking_forever() {
        let (_sender, answers) = channel::<PathFacts>();
        let facts = recv_or_unresolved(answers, Duration::from_millis(20), u64::MAX)
            .expect("timeout yields a fact");
        assert!(facts.unresolved, "a stuck probe fails closed: {facts:?}");
        assert!(facts.canonical.is_none());
    }

    /// A worker whose sender was dropped answers unresolved (fail closed), not a hang.
    #[test]
    fn a_disconnected_worker_fails_closed() {
        let (sender, answers) = channel::<PathFacts>();
        drop(sender);
        let facts = recv_or_unresolved(answers, Duration::from_millis(20), 0).expect("fact");
        assert!(facts.unresolved);
    }
}
