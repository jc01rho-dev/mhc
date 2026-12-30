//! Port of `core/session-artifacts.ts` (senpi#3508).

use std::path::PathBuf;

/// The directory beside a session file that holds the eval logs and managed environments of `maho-codemode` and the
/// memory reports. It goes with the session, so everything that writes there takes the name from here.
pub fn session_artifacts_dir(session_file: &str) -> PathBuf {
    let base = session_file.strip_suffix(".jsonl").unwrap_or(session_file);
    PathBuf::from(format!("{base}-artifacts"))
}

/// Removes a session's artifacts directory; returns the leftover directory and the reason when it cannot.
pub fn remove_session_artifacts(session_file: &str) -> Option<String> {
    let dir = session_artifacts_dir(session_file);
    match std::fs::remove_dir_all(&dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Some(format!("{}: {error}", dir.display()))
        }
        _ => None,
    }
}
