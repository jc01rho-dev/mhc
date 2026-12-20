//! Port of senpi `files/filesystem-answer.ts` (senpi#6736): a filesystem lookup the OS leaves unanswered fails
//! its call after a deadline instead of holding it, and is never read as an absence.

use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::cancel::CancellationToken;
use crate::errors::{MachineOpError, OpErrorCode};

/// How long a filesystem lookup (open, stat, access, readdir, mkdir) may go unanswered before its call fails.
pub const FILESYSTEM_ANSWER_DEADLINE_MS: u64 = 5000;

/// A lookup the filesystem did not answer within `deadline_ms`; the call was abandoned. It converts into an
/// `io_error` [`MachineOpError`] that [`MachineOpError::is_filesystem_not_answering`] recognises.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilesystemNotAnsweringError {
    pub path: PathBuf,
    pub deadline_ms: u64,
}

impl fmt::Display for FilesystemNotAnsweringError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: the filesystem did not answer within {} s, so the call was abandoned (the OS holds lookups in a privacy-protected folder awaiting access approval, or on a stalled mount)",
            self.path.display(),
            self.deadline_ms as f64 / 1000.0,
        )
    }
}

impl std::error::Error for FilesystemNotAnsweringError {}

impl From<FilesystemNotAnsweringError> for MachineOpError {
    fn from(error: FilesystemNotAnsweringError) -> Self {
        let mut converted = Self::new(OpErrorCode::IoError, error.to_string());
        converted.unanswered_path = Some(error.path);
        converted
    }
}

/// Race `lookup` against `signal` and an answer deadline of `deadline_ms`. `Err` is the abort or the deadline;
/// `Ok` carries the lookup's own outcome, so a caller that reports filesystem errors its own way keeps the
/// `io::Error`. The OS can hold a lookup instead of answering it (a macOS privacy prompt nobody answers, a
/// stalled network mount); such a lookup keeps its blocking-pool thread until the OS answers and cannot be
/// cancelled, so the caller is released and the lookup is dropped with its handler detached: an answer that
/// arrives after that, a file handle included, is dropped (closed) with it.
pub async fn lookup_answered<T>(
    lookup: impl Future<Output = io::Result<T>>,
    path: &Path,
    signal: Option<&CancellationToken>,
    deadline_ms: u64,
) -> Result<io::Result<T>, MachineOpError> {
    if signal.is_some_and(CancellationToken::is_cancelled) {
        return Err(MachineOpError::aborted());
    }
    let cancelled = async {
        match signal {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        answer = tokio::time::timeout(Duration::from_millis(deadline_ms), lookup) => {
            answer.map_err(|_elapsed| {
                MachineOpError::from(FilesystemNotAnsweringError {
                    path: path.to_path_buf(),
                    deadline_ms,
                })
            })
        }
        () = cancelled => Err(MachineOpError::aborted()),
    }
}

/// Settle with `lookup`, or fail once `signal` is cancelled or the filesystem has not answered within
/// [`FILESYSTEM_ANSWER_DEADLINE_MS`]. A lookup that fails keeps its classification ([`MachineOpError::from`]).
pub async fn filesystem_answer<T>(
    lookup: impl Future<Output = io::Result<T>>,
    path: &Path,
    signal: Option<&CancellationToken>,
) -> Result<T, MachineOpError> {
    filesystem_answer_ms(lookup, path, signal, FILESYSTEM_ANSWER_DEADLINE_MS).await
}

/// [`filesystem_answer`] with an explicit answer deadline.
pub async fn filesystem_answer_ms<T>(
    lookup: impl Future<Output = io::Result<T>>,
    path: &Path,
    signal: Option<&CancellationToken>,
    deadline_ms: u64,
) -> Result<T, MachineOpError> {
    lookup_answered(lookup, path, signal, deadline_ms)
        .await?
        .map_err(MachineOpError::from)
}

/// `open`, bounded by [`filesystem_answer`]; a handle the filesystem hands over after the call gave up is closed.
pub async fn open_answered(
    path: &Path,
    options: &tokio::fs::OpenOptions,
    signal: Option<&CancellationToken>,
) -> Result<tokio::fs::File, MachineOpError> {
    filesystem_answer(options.open(path), path, signal).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A call that must settle gets an outer bound, so a regression fails its test instead of hanging it.
    const SETTLE_BOUND: Duration = Duration::from_secs(10);

    async fn settles<T>(call: impl Future<Output = T>) -> T {
        tokio::time::timeout(SETTLE_BOUND, call)
            .await
            .expect("the call settled within its bound")
    }

    #[tokio::test]
    async fn a_lookup_the_filesystem_never_answers_fails_naming_the_path() {
        let path = Path::new("/mnt/held/report.png");
        let lookup = std::future::pending::<io::Result<()>>();
        let error = settles(filesystem_answer_ms(lookup, path, None, 20))
            .await
            .expect_err("an unanswered lookup fails the call");
        assert!(error.is_filesystem_not_answering());
        assert_eq!(error.code, OpErrorCode::IoError);
        assert_eq!(error.unanswered_path.as_deref(), Some(path));
        assert_eq!(error.io_kind, None);
        assert_eq!(
            error.message,
            "/mnt/held/report.png: the filesystem did not answer within 0.02 s, so the call was abandoned (the OS holds lookups in a privacy-protected folder awaiting access approval, or on a stalled mount)"
        );
    }

    #[test]
    fn the_default_deadline_reads_as_whole_seconds() {
        let message = FilesystemNotAnsweringError {
            path: PathBuf::from("/Users/me/Library/Mail"),
            deadline_ms: FILESYSTEM_ANSWER_DEADLINE_MS,
        }
        .to_string();
        assert!(message.contains("did not answer within 5 s,"), "{message}");
    }

    #[tokio::test]
    async fn an_answered_lookup_passes_through() {
        let answered = async { Ok::<_, io::Error>(7) };
        let value = settles(filesystem_answer_ms(answered, Path::new("/p"), None, 20))
            .await
            .expect("the lookup was answered");
        assert_eq!(value, 7);
    }

    #[tokio::test]
    async fn a_lookup_the_filesystem_refuses_keeps_its_classification_and_is_not_a_stall() {
        let refused = async { Err::<(), _>(io::Error::from(io::ErrorKind::NotFound)) };
        let error = settles(filesystem_answer_ms(refused, Path::new("/gone"), None, 20))
            .await
            .expect_err("a missing path fails");
        assert!(!error.is_filesystem_not_answering());
        assert_eq!(error.code, OpErrorCode::NotFound);
        assert_eq!(error.io_kind, Some(io::ErrorKind::NotFound));
    }

    #[tokio::test]
    async fn an_answered_not_a_directory_lookup_keeps_its_distinct_kind() {
        let refused = async { Err::<(), _>(io::Error::from(io::ErrorKind::NotADirectory)) };
        let error = settles(filesystem_answer_ms(
            refused,
            Path::new("/file/child"),
            None,
            20,
        ))
        .await
        .expect_err("a path beneath a file fails");
        assert!(!error.is_filesystem_not_answering());
        assert_eq!(error.code, OpErrorCode::NotFound);
        assert_eq!(error.io_kind, Some(io::ErrorKind::NotADirectory));
    }

    #[tokio::test]
    async fn an_answered_lookup_hands_its_own_io_error_back() {
        let refused = async { Err::<(), _>(io::Error::from(io::ErrorKind::NotFound)) };
        let answer = settles(lookup_answered(refused, Path::new("/gone"), None, 20))
            .await
            .expect("the filesystem answered");
        assert_eq!(
            answer.expect_err("the lookup failed").kind(),
            io::ErrorKind::NotFound
        );
    }

    #[tokio::test]
    async fn an_abort_releases_the_caller_before_the_deadline() {
        let signal = CancellationToken::new();
        let lookup = filesystem_answer_ms(
            std::future::pending::<io::Result<()>>(),
            Path::new("/p"),
            Some(&signal),
            600_000,
        );
        let (outcome, ()) = tokio::join!(settles(lookup), async { signal.cancel() });
        let error = outcome.expect_err("an aborted call fails");
        assert_eq!(error.code, OpErrorCode::Aborted);
        assert!(!error.is_filesystem_not_answering());
    }

    #[tokio::test]
    async fn an_aborted_call_never_starts_its_lookup() {
        let signal = CancellationToken::new();
        signal.cancel();
        let started = AtomicBool::new(false);
        let lookup = async {
            started.store(true, Ordering::SeqCst);
            Ok::<_, io::Error>(())
        };
        let error = settles(filesystem_answer_ms(
            lookup,
            Path::new("/p"),
            Some(&signal),
            20,
        ))
        .await
        .expect_err("an aborted call fails");
        assert_eq!(error.code, OpErrorCode::Aborted);
        assert!(!started.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn an_answer_that_arrives_after_the_deadline_is_discarded() {
        let (answer, answered) = tokio::sync::oneshot::channel::<io::Result<u32>>();
        let lookup = async {
            answered
                .await
                .unwrap_or_else(|_| Err(io::Error::other("dropped")))
        };
        let error = settles(filesystem_answer_ms(lookup, Path::new("/p"), None, 20))
            .await
            .expect_err("the lookup stalled");
        assert!(error.is_filesystem_not_answering());
        assert!(answer.send(Ok(1)).is_err());
    }
}
