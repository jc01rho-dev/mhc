//! What an onboarding failure reason may say about an error (omo `describeReadFailure`, #15352 / #15358 / #15359).
//!
//! A reason reaches the desktop's onboarding rows, the first-prompt context, the onboarding tools' results and the
//! onboarding RPC replies. An I/O error's text can name an absolute path (the user's home), a parser error can
//! quote what it parsed, and a launcher or provider message can quote a request. So a reason never carries an
//! error's own text: it names a kind from this fixed vocabulary, and a parse error adds only a position.

use std::io::{Error, ErrorKind};

/// The reason for an error that fits none of the kinds below.
pub const UNEXPECTED_ERROR: &str = "an unexpected error";

/// The errno name (`ENOENT`, `EACCES`, ...) of a filesystem failure, from its portable [`ErrorKind`].
#[must_use]
pub fn describe_io_failure(error: &Error) -> String {
    let code = match error.kind() {
        ErrorKind::NotFound => "ENOENT",
        ErrorKind::PermissionDenied => "EACCES",
        ErrorKind::AlreadyExists => "EEXIST",
        ErrorKind::IsADirectory => "EISDIR",
        ErrorKind::NotADirectory => "ENOTDIR",
        ErrorKind::DirectoryNotEmpty => "ENOTEMPTY",
        ErrorKind::StorageFull => "ENOSPC",
        ErrorKind::ReadOnlyFilesystem => "EROFS",
        ErrorKind::InvalidInput => "EINVAL",
        ErrorKind::TimedOut => "ETIMEDOUT",
        ErrorKind::Interrupted => "EINTR",
        ErrorKind::ResourceBusy => "EBUSY",
        _ => return UNEXPECTED_ERROR.to_owned(),
    };
    code.to_owned()
}

/// `not valid JSON`, with the line and column where the parse stopped (never the text around it).
#[must_use]
pub fn describe_json_failure(error: &serde_json::Error) -> String {
    match (error.line(), error.column()) {
        (0, _) => "not valid JSON".to_owned(),
        (line, column) => format!("not valid JSON at line {line} column {column}"),
    }
}

#[cfg(test)]
#[path = "failure_kind_tests.rs"]
mod tests;
