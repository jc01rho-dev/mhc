//! The authorized append read (`agents/prompt-append-read.ts`): the path is opened once and the
//! object that was opened is judged, not the name, so a replacement between authorization and the
//! open cannot reach an agent's instructions.

use std::fs::{File, Metadata, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

/// The largest append read; a prompt fragment is text, and the read repeats on every agent table
/// build.
pub const PROMPT_APPEND_MAX_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptAppendFailureReason {
    MalformedUri,
    PathRejected,
    MissingFile,
    UnreadableFile,
    TooLarge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptAppendResolution {
    Resolved(String),
    Failed {
        reason: PromptAppendFailureReason,
        target_path: Option<PathBuf>,
    },
}

impl PromptAppendResolution {
    pub(crate) fn failed(reason: PromptAppendFailureReason, target_path: Option<PathBuf>) -> Self {
        Self::Failed {
            reason,
            target_path,
        }
    }
}

/// Opens `canonical_path` and reads it only when the opened object is a regular file whose own
/// location is `authorized` and whose size is within [`PROMPT_APPEND_MAX_BYTES`].
pub fn read_authorized_file(
    file_path: &Path,
    canonical_path: &Path,
    authorized: &dyn Fn(&Path) -> bool,
) -> PromptAppendResolution {
    let failed = |reason| PromptAppendResolution::failed(reason, Some(file_path.to_path_buf()));
    let Ok(mut file) = open_non_blocking(canonical_path) else {
        return failed(PromptAppendFailureReason::UnreadableFile);
    };
    let Ok(opened) = file.metadata() else {
        return failed(PromptAppendFailureReason::UnreadableFile);
    };
    if !opened.is_file() {
        return failed(PromptAppendFailureReason::UnreadableFile);
    }
    if !opened_object_authorized(&file, canonical_path, &opened, authorized) {
        return failed(PromptAppendFailureReason::PathRejected);
    }
    if opened.len() > PROMPT_APPEND_MAX_BYTES {
        return failed(PromptAppendFailureReason::TooLarge);
    }
    let mut content = String::new();
    match file
        .by_ref()
        .take(PROMPT_APPEND_MAX_BYTES)
        .read_to_string(&mut content)
    {
        Ok(_) => PromptAppendResolution::Resolved(content),
        Err(_) => failed(PromptAppendFailureReason::UnreadableFile),
    }
}

// Non-blocking, so a FIFO cannot stall the config load before the descriptor is judged.
#[cfg(unix)]
fn open_non_blocking(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

#[cfg(not(unix))]
fn open_non_blocking(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().read(true).open(path)
}

/// Linux names the object behind a descriptor; elsewhere the path is resolved again after the
/// open and must still be authorized and name the same file.
#[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
fn opened_object_authorized(
    file: &File,
    canonical_path: &Path,
    opened: &Metadata,
    authorized: &dyn Fn(&Path) -> bool,
) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        if let Ok(location) = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())) {
            return authorized(&location);
        }
    }
    let Ok(reresolved) = std::fs::canonicalize(canonical_path) else {
        return false;
    };
    let Ok(named) = std::fs::metadata(&reresolved) else {
        return false;
    };
    authorized(&reresolved) && same_file(opened, &named)
}

#[cfg(unix)]
fn same_file(opened: &Metadata, named: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    opened.dev() == named.dev() && opened.ino() == named.ino()
}

#[cfg(not(unix))]
fn same_file(opened: &Metadata, named: &Metadata) -> bool {
    opened.len() == named.len() && opened.modified().ok() == named.modified().ok()
}
