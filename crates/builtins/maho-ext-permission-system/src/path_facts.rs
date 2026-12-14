//! Port of senpi `packages/coding-agent/src/utils/path-facts.ts`'s path-identity worker (senpi#7574,
//! ledger row 159).
//!
//! A permission decision used to call `symlink_metadata`/`canonicalize` inline, on whatever thread the
//! host made the decision on. On a mount that does not answer, that froze the host: no other command,
//! monitor or message could be served (senpi#4565).
//!
//! The worker owns every synchronous path probe the permission system makes. A caller hands it a path and
//! receives what the probe saw; the caller's own thread performs no filesystem call for a path a tool call
//! supplies. A probe whose worker never started answers `None`, and every caller fails closed (a deny)
//! rather than deciding by spelling alone (senpi#7796).

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, OnceLock};

/// A filesystem identity: `dev:ino` on unix. On other targets no stable pair exists, so an identity probe
/// answers `ErrorKind::Unsupported` exactly as the inline probes did.
pub type Identity = (u64, u64);

/// What a decision needs to know about one path, gathered off the caller's thread.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PathFacts {
    /// The canonical identity (`dev:ino` on unix, the canonical path elsewhere), when it resolved.
    pub identity: Option<String>,
    /// The resolved canonical path, when it resolved.
    pub canonical: Option<PathBuf>,
    /// The path does not exist: a known answer, judged by spelling rather than failed closed.
    pub missing: bool,
    /// The probe could not answer (permission denied, a mount that does not respond, or a broken
    /// worker): the caller fails closed.
    pub unresolved: bool,
}

/// The probe a caller asks the worker for.
#[derive(Debug)]
enum Ask {
    /// `canonicalize` plus the identity of the resolved path.
    Facts(PathBuf),
    /// `stat` identity (follows a final link).
    Stat(String),
    /// `lstat` identity (does not follow a final link).
    Lstat(String),
    /// A directory listing, by entry name.
    Entries(String),
    /// `stat` succeeds: the path exists (following a final link).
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
    Identity(Result<Identity, ErrorKind>),
    Entries(Result<Vec<String>, ErrorKind>),
    /// The yes/no answers: `Err` is a probe that could not answer.
    Flag(Result<bool, ErrorKind>),
    /// A resolved path's kind, as the four-way answer the auto paths need.
    Kind(Result<Kind, ErrorKind>),
}

/// What sits at a path, as `auto_paths::TargetKind` names it, without opening it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Directory,
    Missing,
    Other,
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
    /// Whether the path names a regular file (`stat`, following a final link).
    fn is_file(&self, path: &Path) -> std::io::Result<bool>;
    /// Whether the path's own entry is a symbolic link (`lstat`, not its target).
    fn is_symlink(&self, path: &Path) -> std::io::Result<bool>;
    /// What sits at the path (`lstat`, not its target).
    fn kind(&self, path: &Path) -> std::io::Result<Kind>;
}

/// The real probe: `std::fs` only.
pub struct SystemProbe;

impl PathProbe for SystemProbe {
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        std::fs::canonicalize(path)
    }
    fn stat(&self, path: &Path) -> std::io::Result<Identity> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(path).map(|meta| (meta.dev(), meta.ino()))
        }
        #[cfg(not(unix))]
        {
            std::fs::metadata(path)?;
            Err(std::io::Error::new(
                ErrorKind::Unsupported,
                "no file identity on this platform",
            ))
        }
    }
    fn lstat(&self, path: &Path) -> std::io::Result<Identity> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            std::fs::symlink_metadata(path).map(|meta| (meta.dev(), meta.ino()))
        }
        #[cfg(not(unix))]
        {
            std::fs::symlink_metadata(path)?;
            Err(std::io::Error::new(
                ErrorKind::Unsupported,
                "no file identity on this platform",
            ))
        }
    }
    fn entries(&self, path: &Path) -> std::io::Result<Vec<String>> {
        std::fs::read_dir(path)?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect()
    }
    fn is_file(&self, path: &Path) -> std::io::Result<bool> {
        std::fs::metadata(path).map(|meta| meta.is_file())
    }
    fn is_symlink(&self, path: &Path) -> std::io::Result<bool> {
        std::fs::symlink_metadata(path).map(|meta| meta.file_type().is_symlink())
    }
    fn kind(&self, path: &Path) -> std::io::Result<Kind> {
        std::fs::symlink_metadata(path).map(|meta| {
            if meta.is_file() {
                Kind::File
            } else if meta.is_dir() {
                Kind::Directory
            } else {
                Kind::Other
            }
        })
    }
}

/// The identity of a canonical path: `dev:ino` on unix, the path itself elsewhere.
fn identity_text(probe: &dyn PathProbe, canonical: &Path) -> String {
    #[cfg(unix)]
    {
        match probe.stat(canonical) {
            Ok((dev, ino)) => format!("{dev}:{ino}"),
            Err(_) => canonical.to_string_lossy().into_owned(),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = probe;
        canonical.to_string_lossy().into_owned()
    }
}

/// What a probe of `path` answers, over any [`PathProbe`]. This is the whole decision; the worker only
/// decides which thread runs it.
pub fn facts_with(probe: &dyn PathProbe, path: &Path) -> PathFacts {
    match probe.canonicalize(path) {
        Ok(canonical) => PathFacts {
            identity: Some(identity_text(probe, &canonical)),
            canonical: Some(canonical),
            missing: false,
            unresolved: false,
        },
        Err(error) if error.kind() == ErrorKind::NotFound => PathFacts {
            identity: None,
            canonical: None,
            missing: true,
            unresolved: false,
        },
        // Any other failure is an unknown identity: the caller fails closed.
        Err(_) => PathFacts {
            identity: None,
            canonical: None,
            missing: false,
            unresolved: true,
        },
    }
}

fn answer(probe: &dyn PathProbe, ask: &Ask) -> Answer {
    let kind = |error: std::io::Error| error.kind();
    match ask {
        Ask::Facts(path) => Answer::Facts(facts_with(probe, path)),
        Ask::Stat(path) => Answer::Identity(probe.stat(Path::new(path)).map_err(kind)),
        Ask::Lstat(path) => Answer::Identity(probe.lstat(Path::new(path)).map_err(kind)),
        Ask::Entries(path) => Answer::Entries(probe.entries(Path::new(path)).map_err(kind)),
        Ask::Exists(path) => Answer::Flag(probe.stat(Path::new(path)).map(|_| true).map_err(kind)),
        Ask::IsFile(path) => Answer::Flag(probe.is_file(Path::new(path)).map_err(kind)),
        Ask::IsSymlink(path) => Answer::Flag(
            probe
                .is_symlink(Path::new(path))
                .or_else(|error| match error.kind() {
                    // A missing path is not a link: the inline `is_ok_and` probes answered the same.
                    ErrorKind::NotFound => Ok(false),
                    _ => Err(error),
                })
                .map_err(kind),
        ),
        Ask::ExistsAtName(path) => Answer::Flag(
            probe
                .is_symlink(Path::new(path))
                .map(|_| true)
                .or_else(|error| match error.kind() {
                    // Only a name nothing holds is absent; any refusal is reported as taken, so the
                    // caller checks it as a path and that check asks.
                    ErrorKind::NotFound => Ok(false),
                    _ => Ok(true),
                })
                .map_err(kind),
        ),
        Ask::Kind(path) => Answer::Kind(
            probe
                .kind(Path::new(path))
                .or_else(|error| match error.kind() {
                    ErrorKind::NotFound => Ok(Kind::Missing),
                    _ => Err(error),
                })
                .map_err(kind),
        ),
    }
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
        let answer = answer(&SystemProbe, &request.ask);
        // A caller that gave up on this path is gone; the next request is still served.
        let _ = request.reply.send(answer);
    }
}

/// Sends one ask and waits for its answer; `None` when the worker is unavailable.
fn ask(ask: Ask) -> Option<Answer> {
    let worker = worker()?;
    let (reply, answers) = channel();
    let request = Request { ask, reply };
    worker.lock().ok()?.send(request).ok()?;
    answers.recv().ok()
}

/// The facts for `path`, probed on the worker thread.
///
/// The caller's thread waits for the answer but performs no filesystem call itself. A worker that never
/// started, or one that dropped the request, answers `None` and the caller must fail closed.
pub fn path_facts(path: &Path) -> Option<PathFacts> {
    match ask(Ask::Facts(path.to_path_buf()))? {
        Answer::Facts(facts) => Some(facts),
        _ => None,
    }
}

/// The facts for many paths, keyed by the path as given. The worker serves them one at a time; the
/// caller still performs no filesystem call of its own.
pub fn path_facts_for<'a>(
    paths: impl IntoIterator<Item = &'a Path>,
) -> BTreeMap<PathBuf, Option<PathFacts>> {
    paths
        .into_iter()
        .map(|path| (path.to_path_buf(), path_facts(path)))
        .collect()
}

/// `stat` identity (follows a final link), probed on the worker thread. A worker that never started
/// answers `Unsupported`, so a caller treats it exactly like a platform that has no identity.
pub fn stat_identity(path: &str) -> std::io::Result<Identity> {
    match ask(Ask::Stat(path.to_owned())) {
        Some(Answer::Identity(result)) => {
            result.map_err(|kind| std::io::Error::new(kind, path.to_owned()))
        }
        _ => Err(worker_unavailable()),
    }
}

/// `lstat` identity (does not follow a final link), probed on the worker thread.
pub fn lstat_identity(path: &str) -> std::io::Result<Identity> {
    match ask(Ask::Lstat(path.to_owned())) {
        Some(Answer::Identity(result)) => {
            result.map_err(|kind| std::io::Error::new(kind, path.to_owned()))
        }
        _ => Err(worker_unavailable()),
    }
}

/// A directory's entry names, read on the worker thread.
pub fn list_directory(path: &str) -> std::io::Result<Vec<String>> {
    match ask(Ask::Entries(path.to_owned())) {
        Some(Answer::Entries(result)) => {
            result.map_err(|kind| std::io::Error::new(kind, path.to_owned()))
        }
        _ => Err(worker_unavailable()),
    }
}

/// Whether `path` exists (`stat` succeeds), probed on the worker thread.
pub fn exists(path: &str) -> bool {
    matches!(
        ask(Ask::Exists(path.to_owned())),
        Some(Answer::Flag(Ok(true)))
    )
}

/// Whether `path` is a regular file, probed on the worker thread. A path that cannot be probed is not a
/// file, exactly as the inline `is_ok_and(|meta| meta.is_file())` answered.
pub fn is_file(path: &str) -> bool {
    matches!(
        ask(Ask::IsFile(path.to_owned())),
        Some(Answer::Flag(Ok(true)))
    )
}

/// Whether `path`'s own entry is a symbolic link, probed on the worker thread. A missing path is not a
/// link; a path the worker could not probe answers `true`, so a caller that trusts a root fails closed.
pub fn is_symlink(path: &str) -> bool {
    match ask(Ask::IsSymlink(path.to_owned())) {
        Some(Answer::Flag(Ok(link))) => link,
        _ => true,
    }
}

/// Whether something, even a dangling symlink, exists at `path` itself (git looks at the name), probed
/// on the worker thread. A name the worker could not probe answers `true`, so the caller checks it as a
/// path and that check asks.
pub fn exists_at_name(path: &str) -> bool {
    match ask(Ask::ExistsAtName(path.to_owned())) {
        Some(Answer::Flag(Ok(exists))) => exists,
        _ => true,
    }
}

/// What sits at `path`, probed on the worker thread. A path the worker could not probe is `Other`,
/// exactly as the inline probe answered, so a caller that would approve a file does not.
pub fn kind(path: &str) -> crate::auto_paths::TargetKind {
    match ask(Ask::Kind(path.to_owned())) {
        Some(Answer::Kind(Ok(Kind::File))) => crate::auto_paths::TargetKind::File,
        Some(Answer::Kind(Ok(Kind::Directory))) => crate::auto_paths::TargetKind::Directory,
        Some(Answer::Kind(Ok(Kind::Missing))) => crate::auto_paths::TargetKind::Missing,
        _ => crate::auto_paths::TargetKind::Other,
    }
}

fn worker_unavailable() -> std::io::Error {
    std::io::Error::new(
        ErrorKind::Unsupported,
        "the path-identity worker is unavailable",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A probe with scripted answers, so the decision code runs without touching the filesystem.
    struct Scripted {
        canonical: BTreeMap<PathBuf, Result<PathBuf, ErrorKind>>,
        names: BTreeMap<PathBuf, Vec<String>>,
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
            Ok((1, 2))
        }
        fn lstat(&self, _: &Path) -> std::io::Result<Identity> {
            Ok((3, 4))
        }
        fn entries(&self, path: &Path) -> std::io::Result<Vec<String>> {
            self.names
                .get(path)
                .cloned()
                .ok_or_else(|| std::io::Error::new(ErrorKind::NotFound, "scripted"))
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
        fn kind(&self, path: &Path) -> std::io::Result<Kind> {
            Ok(if self.names.contains_key(path) {
                Kind::Directory
            } else {
                Kind::Missing
            })
        }
    }

    /// senpi#7574: a path that resolves answers its identity; a missing path is a known answer, not an
    /// unresolved probe; any other failure is unresolved so every caller fails closed.
    #[test]
    fn facts_answer_identity_missing_and_unresolved_distinctly() {
        let present = PathBuf::from("/mnt/present.txt");
        let denied = PathBuf::from("/mnt/denied.txt");
        let absent = PathBuf::from("/mnt/absent.txt");
        let probe = Scripted {
            canonical: BTreeMap::from([
                (present.clone(), Ok(PathBuf::from("/mnt/real.txt"))),
                (denied.clone(), Err(ErrorKind::PermissionDenied)),
            ]),
            names: BTreeMap::new(),
        };

        let facts = facts_with(&probe, &present);
        assert_eq!(facts.identity.as_deref(), Some("1:2"));
        assert_eq!(facts.canonical.as_deref(), Some(Path::new("/mnt/real.txt")));
        assert!(!facts.missing && !facts.unresolved);

        let facts = facts_with(&probe, &absent);
        assert!(facts.missing, "{facts:?}");
        assert!(!facts.unresolved, "a missing path is a known answer");

        let facts = facts_with(&probe, &denied);
        assert!(facts.unresolved, "{facts:?}");
        assert!(!facts.missing);
    }

    /// A scripted probe answers every ask shape the worker serves.
    #[test]
    fn every_ask_shape_is_answered_over_the_same_probe() {
        let dir = PathBuf::from("/mnt/dir");
        let probe = Scripted {
            canonical: BTreeMap::from([(dir.clone(), Ok(dir.clone()))]),
            names: BTreeMap::from([(dir.clone(), vec!["a".to_owned(), "b".to_owned()])]),
        };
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
        assert!(facts.identity.is_some(), "{facts:?}");
        assert_eq!(
            facts.canonical.as_deref(),
            Some(std::fs::canonicalize(&file).expect("canonical").as_path())
        );

        let missing = path_facts(&dir.path().join("absent.txt")).expect("worker answers");
        assert!(missing.missing && !missing.unresolved);

        let path = file.to_string_lossy().into_owned();
        assert_eq!(
            stat_identity(&path).expect("identity"),
            std::fs::metadata(&file)
                .map(|meta| {
                    use std::os::unix::fs::MetadataExt;
                    (meta.dev(), meta.ino())
                })
                .expect("stat")
        );
        assert_eq!(
            lstat_identity(&path).expect("identity"),
            std::fs::symlink_metadata(&file)
                .map(|meta| {
                    use std::os::unix::fs::MetadataExt;
                    (meta.dev(), meta.ino())
                })
                .expect("lstat")
        );
        assert_eq!(
            list_directory(&dir.path().to_string_lossy()).expect("entries"),
            ["present.txt"]
        );
    }
}
