//! Whether a move's landing file is taken (senpi#6471, #8288 review). A file there that holds another session, or
//! a copy of the moved session that can still be written, occupies it; so does anything else by that name that is
//! not this session's file. A sealed predecessor of the moved session does not: the import replaces that one. Both
//! steps ask this one question, so they cannot come to disagree: `prepare` asks before the source releases and
//! only reads, and the import asks again inside its commit, because the folder can change between.
use super::ownership::{SessionOwnership, header_session_id, session_ownership};
use std::path::Path;

/// `MoveTargetOccupiedError` (`code: "move_target_occupied"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveTargetOccupiedError {
    target: String,
}

impl MoveTargetOccupiedError {
    pub const CODE: &'static str = "move_target_occupied";

    pub fn new(target: impl std::fmt::Display) -> Self {
        Self {
            target: target.to_string(),
        }
    }
}

impl std::fmt::Display for MoveTargetOccupiedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: a session that can still be written already sits at {}; the moved session was not imported over it. Close or move that session first, then send it again.",
            Self::CODE,
            self.target
        )
    }
}

impl std::error::Error for MoveTargetOccupiedError {}

/// What stands where a moved session would land: nothing, its own sealed predecessor, or something that keeps the place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LandingFile {
    Free,
    Predecessor,
    Occupied,
}

/// Whether a move's landing file is taken. What stands at `target`, without following a link; only "nothing by
/// that name" is free. A link (wherever it leads, even to a sealed copy of this session) or any other entry that is
/// not a regular file keeps the name and is occupied without being read. Any other failure to look is thrown: a
/// place that cannot be looked at is never free.
pub async fn landing_file(target: &Path, session_id: &str) -> Result<LandingFile, String> {
    let metadata = match tokio::fs::symlink_metadata(target).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(LandingFile::Free),
        Err(error) => return Err(error.to_string()),
    };
    if !metadata.is_file() {
        return Ok(LandingFile::Occupied);
    }
    let entries = super::entries(target).await;
    Ok(
        if header_session_id(&entries) != Some(session_id)
            || session_ownership(&entries) == SessionOwnership::Writable
        {
            LandingFile::Occupied
        } else {
            LandingFile::Predecessor
        },
    )
}
