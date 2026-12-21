use super::sink::search_reader;
use crate::cancel::{CancelToken, Checkpoint};
use crate::identity::Identities;
use crate::walk::Candidate;
use crate::{GrepMatch, GrepOptions, GrepWarning};
use grep_regex::RegexMatcher;
use std::fs::File;
use std::io;
use std::path::Path;

#[derive(Default)]
pub(super) struct FileResult {
    pub(super) rows: Vec<GrepMatch>,
    pub(super) matching: u32,
    pub(super) per_file_limit: bool,
    pub(super) binary: bool,
    pub(super) warning: Option<GrepWarning>,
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

fn search_file(
    candidate: &Candidate,
    options: &GrepOptions,
    regex: &RegexMatcher,
    cancel: &CancelToken,
    identities: &Identities,
) -> io::Result<FileResult> {
    cancel.check(Checkpoint::BeforeRead)?;
    let file = open_candidate(&candidate.path)?;
    let info = file.metadata()?;
    if !info.is_file() {
        return Err(io::Error::other("candidate is no longer a regular file"));
    }
    // Check the opened descriptor itself before reading a byte: catches both Windows hard links and TOCTOU swaps.
    if identities.of_open_file(&file, &info)?.is_some() {
        return Ok(FileResult::default());
    }
    cancel.check(Checkpoint::Read)?;
    search_reader(candidate, options, regex, cancel, file)
}

pub(super) fn search_one(
    candidate: &Candidate,
    options: &GrepOptions,
    regex: &RegexMatcher,
    cancel: &CancelToken,
    identities: &Identities,
) -> io::Result<FileResult> {
    match search_file(candidate, options, regex, cancel, identities) {
        Ok(result) => Ok(result),
        Err(error) if cancel.is_aborted() || cancel.timed_out() => Err(error),
        Err(error) => Ok(FileResult {
            warning: Some(GrepWarning {
                path: Some(candidate.display.clone()),
                code: "IO_ERROR".into(),
                message: error.to_string(),
            }),
            ..FileResult::default()
        }),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn candidate_replaced_by_fifo_returns_without_a_writer() {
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
            let result = search_file(
                &candidate,
                &options,
                &regex,
                &CancelToken::new(None),
                &Identities::new::<&Path>(&[]),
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
}
