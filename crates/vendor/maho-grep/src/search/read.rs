use super::sink::{build_searcher, search_reader};
use crate::cancel::{CancelToken, Checkpoint};
use crate::identity::Identities;
use crate::walk::Candidate;
use crate::{GrepMatch, GrepMode, GrepOptions, GrepWarning};
use grep_regex::RegexMatcher;
use grep_searcher::Searcher;
use std::cell::RefCell;
use std::fs::File;
use std::io;
use std::path::Path;

#[derive(Default)]
pub(super) struct FileResult {
    pub(super) rows: Vec<GrepMatch>,
    pub(super) matching: u32,
    pub(super) per_file_limit: bool,
    pub(super) binary: bool,
    pub(super) warning: Option<Box<GrepWarning>>,
}

/// Per-worker reusable search state so each rayon worker allocates one
/// `Searcher` line buffer (and, lazily, one NUL tail-scan buffer) instead of
/// allocating 128 KiB per file.
pub(super) struct WorkerState {
    searcher: Searcher,
    nul_buf: Vec<u8>,
}

/// Searcher-shaping options: (context before, context after, multiline).
type WorkerKey = (usize, usize, bool);

fn worker_key(options: &GrepOptions) -> WorkerKey {
    let content = options.mode() == GrepMode::Content;
    (
        if content {
            options.context_before.unwrap_or(0) as usize
        } else {
            0
        },
        if content {
            options.context_after.unwrap_or(0) as usize
        } else {
            0
        },
        options.multiline.unwrap_or(false),
    )
}

thread_local! {
    static WORKER: RefCell<Option<(WorkerKey, WorkerState)>> = const { RefCell::new(None) };
}

impl WorkerState {
    pub(super) fn new(options: &GrepOptions) -> Self {
        Self {
            searcher: build_searcher(options),
            nul_buf: Vec::new(),
        }
    }

    /// Runs `f` with this thread's reusable worker, rebuilding it only when the
    /// searcher-shaping options changed, so each worker thread keeps one
    /// `Searcher` across rayon splits and chunks.
    pub(super) fn with<R>(options: &GrepOptions, f: impl FnOnce(&mut WorkerState) -> R) -> R {
        let key = worker_key(options);
        WORKER.with(|slot| {
            let mut slot = slot.borrow_mut();
            let stale = match slot.as_ref() {
                Some((current, _)) => *current != key,
                None => true,
            };
            if stale {
                *slot = Some((key, Self::new(options)));
            }
            let Some((_, worker)) = slot.as_mut() else {
                unreachable!("worker state initialized above")
            };
            f(worker)
        })
    }
}

fn open_candidate(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        #[cfg(any(
            target_os = "illumos",
            target_os = "solaris",
            all(
                any(target_os = "linux", target_os = "android"),
                any(
                    target_arch = "mips",
                    target_arch = "mips64",
                    target_arch = "mips32r6",
                    target_arch = "mips64r6"
                )
            )
        ))]
        const O_NONBLOCK: i32 = 0x0080;
        #[cfg(all(
            any(target_os = "linux", target_os = "android"),
            any(target_arch = "sparc", target_arch = "sparc64")
        ))]
        const O_NONBLOCK: i32 = 0x4000;
        #[cfg(all(
            any(target_os = "linux", target_os = "android"),
            not(any(
                target_arch = "mips",
                target_arch = "mips64",
                target_arch = "mips32r6",
                target_arch = "mips64r6",
                target_arch = "sparc",
                target_arch = "sparc64"
            ))
        ))]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "illumos",
            target_os = "solaris"
        )))]
        const O_NONBLOCK: i32 = 0x0004;
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, O_NONBLOCK);
        options.open(path)
    }
    #[cfg(not(unix))]
    {
        File::open(path)
    }
}

/// The heap a multiline search may use. grep-searcher default is unbounded; a file with no newline would
/// otherwise be buffered in full before it can be searched. The bound is generous for ordinary sources and turns
/// an oversized single line into a search error instead of an OOM.
pub(super) const SEARCH_HEAP_LIMIT: usize = 64 * 1024 * 1024;

fn identity_refused(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("IDENTITY_FILE_REFUSED {}", path.display()),
    )
}

fn search_file(
    candidate: &Candidate,
    options: &GrepOptions,
    regex: &RegexMatcher,
    cancel: &CancelToken,
    identities: &Identities,
    worker: &mut WorkerState,
) -> io::Result<FileResult> {
    cancel.check(Checkpoint::BeforeRead)?;
    let file = open_candidate(&candidate.path)?;
    let metadata = file.metadata()?;
    // Compared again with what each identity path names now: one rotated in after the search began is refused too.
    for path in identities.paths() {
        match same_identity(&file, &metadata, path) {
            Ok(true) => return Err(identity_refused(path)),
            Ok(false) => {}
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.kind() == io::ErrorKind::NotADirectory => {}
            Err(error) => return Err(error),
        }
    }
    if !metadata.is_file() {
        return Err(io::Error::other("candidate is no longer a regular file"));
    }
    // The descriptor is what gets read, so it is what is checked: a candidate swapped for a hard link to an identity
    // after the walk is refused here, whatever its name (senpi#7528). The caller skips it with a warning.
    if let Some(identity) = identities.of_open_file(&file, &metadata)? {
        return Err(identity_refused(identity));
    }
    cancel.check(Checkpoint::Read)?;
    search_reader(
        &mut worker.searcher,
        candidate,
        options,
        regex,
        cancel,
        &mut worker.nul_buf,
        file,
    )
}

#[cfg(unix)]
fn same_identity(_: &std::fs::File, info: &std::fs::Metadata, path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let protected = std::fs::metadata(path)?;
    Ok((protected.dev(), protected.ino()) == (info.dev(), info.ino()))
}

#[cfg(windows)]
fn same_identity(file: &std::fs::File, _: &std::fs::Metadata, path: &Path) -> io::Result<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    let protected = std::fs::File::options().access_mode(0).open(path)?;
    Ok(same_file::Handle::from_file(protected)? == same_file::Handle::from_file(file.try_clone()?)?)
}

#[cfg(not(any(unix, windows)))]
fn same_identity(_: &std::fs::File, _: &std::fs::Metadata, _: &Path) -> io::Result<bool> {
    Err(io::ErrorKind::Unsupported.into())
}

pub(super) fn search_one(
    candidate: &Candidate,
    options: &GrepOptions,
    regex: &RegexMatcher,
    cancel: &CancelToken,
    identities: &Identities,
    worker: &mut WorkerState,
) -> io::Result<FileResult> {
    match search_file(candidate, options, regex, cancel, identities, worker) {
        Ok(result) => Ok(result),
        Err(error) if cancel.is_aborted() || cancel.timed_out() => Err(error),
        Err(error) => Ok(FileResult {
            warning: Some(Box::new(GrepWarning {
                path: Some(candidate.display.clone()),
                code: "IO_ERROR".into(),
                message: error.to_string(),
            })),
            ..FileResult::default()
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn candidate_replaced_by_fifo_returns_without_a_writer() {
        use std::sync::mpsc;
        use std::time::Duration;

        let _gate = crate::test_stats::shared();
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("candidate");
        std::fs::write(&path, "regular file").expect("candidate");
        let candidate = Candidate {
            path: path.clone(),
            display: "candidate".into(),
        };
        std::fs::remove_file(&path).expect("replace candidate");
        assert!(std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .expect("mkfifo")
            .success());
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let options = GrepOptions {
                pattern: "needle".into(),
                ..Default::default()
            };
            let regex = crate::matcher::compile(&options).expect("regex");
            let mut worker = WorkerState::new(&options);
            let result = search_file(
                &candidate,
                &options,
                &regex,
                &CancelToken::new(None),
                &Identities::new::<&Path>(&[]),
                &mut worker,
            );
            tx.send(result.err().map(|error| error.kind())).expect("result");
        });
        let observed = rx.recv_timeout(Duration::from_secs(5));
        let _release = if observed.is_err() {
            Some(
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .expect("release FIFO"),
            )
        } else {
            None
        };
        worker.join().expect("worker");
        assert_eq!(
            observed.expect("FIFO open must not block"),
            Some(io::ErrorKind::Other)
        );
    }

    fn candidate(path: &Path) -> Candidate {
        Candidate {
            path: path.to_path_buf(),
            display: "candidate".into(),
        }
    }

    #[test]
    fn a_candidate_that_is_an_identity_when_opened_is_skipped_unread() {
        // Given: the walk saw alias.txt as an ordinary file; opened now, it is a hard link to the identity
        let _gate = crate::test_stats::shared();
        let dir = tempfile::tempdir().unwrap();
        let identity = dir.path().join("device-identity.json");
        std::fs::write(&identity, "needle in the identity\n").unwrap();
        let alias = dir.path().join("alias.txt");
        std::fs::hard_link(&identity, &alias).unwrap();
        let plain = dir.path().join("plain.txt");
        std::fs::write(&plain, "needle in a normal file\n").unwrap();
        let identities = Identities::new(&[identity.to_str().unwrap().to_owned()]);
        let options = GrepOptions {
            pattern: "needle".into(),
            ..GrepOptions::default()
        };
        let regex = crate::matcher::compile(&options).unwrap();
        let cancel = CancelToken::new(None);
        let mut worker = WorkerState::new(&options);

        // When
        let refused = search_one(
            &candidate(&alias),
            &options,
            &regex,
            &cancel,
            &identities,
            &mut worker,
        )
        .unwrap();
        let control = search_one(
            &candidate(&plain),
            &options,
            &regex,
            &cancel,
            &identities,
            &mut worker,
        )
        .unwrap();

        // Then: nothing of the identity is read and the skip is reported; a normal file is still searched
        assert_eq!(refused.matching, 0);
        assert!(refused.rows.is_empty());
        let warning = refused.warning.expect("a refused file is reported");
        assert!(
            warning.message.starts_with("IDENTITY_FILE_REFUSED"),
            "{}",
            warning.message
        );
        assert_eq!(control.matching, 1);
        assert!(control.warning.is_none());
    }
}
