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
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, OnceLock};

/// What a decision needs to know about one path, gathered off the caller's thread.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PathFacts {
    /// The canonical identity (`dev:ino` on unix, the canonical path elsewhere), when it resolved.
    pub identity: Option<String>,
    /// The resolved canonical path, when it resolved.
    pub canonical: Option<PathBuf>,
    /// The probe could not answer (permission denied, a mount that does not respond, or a broken
    /// worker): the caller fails closed.
    pub unresolved: bool,
}

/// One probe the worker performs.
#[derive(Debug)]
struct Request {
    path: PathBuf,
    reply: Sender<PathFacts>,
}

type Worker = Mutex<Sender<Request>>;

static WORKER: OnceLock<Option<Worker>> = OnceLock::new();

/// The shared worker's sender, started on first use. `None` when the worker thread could not start:
/// every caller then fails closed.
fn worker() -> Option<&'static Worker> {
    WORKER
        .get_or_init(|| {
            let (sender, receiver) = channel::<Request>();
            std::thread::Builder::new()
                .name("maho-path-identity".to_owned())
                .spawn(move || serve(&receiver))
                .ok()
                .map(|_| Mutex::new(sender))
        })
        .as_ref()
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
            canonical: Some(canonical),
            unresolved: false,
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => PathFacts {
            identity: None,
            canonical: None,
            unresolved: false,
        },
        // Any other failure is an unknown identity: the caller fails closed.
        Err(_) => PathFacts {
            identity: None,
            canonical: None,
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

/// The facts for `path`, probed on the worker thread.
///
/// The caller's thread waits for the answer but performs no filesystem call itself. A worker that never
/// started, or one that dropped the request, answers `None` and the caller must fail closed.
pub fn path_facts(path: &Path) -> Option<PathFacts> {
    let worker = worker()?;
    let (reply, answers) = channel();
    let request = Request {
        path: path.to_path_buf(),
        reply,
    };
    worker.lock().ok()?.send(request).ok()?;
    answers.recv().ok()
}

/// The facts for many paths in one worker round trip, keyed by the path as given.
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
}
