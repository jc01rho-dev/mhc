//! Whether a move's landing file is taken (senpi#6471, #8288 review). A file there that holds another session, or
//! a copy of the moved session that can still be written, occupies it; so does anything else by that name that is
//! not this session's file. A sealed predecessor of the moved session does not: the import replaces that one. Both
//! steps ask this one question, so they cannot come to disagree: `prepare` asks before the source releases and
//! only reads, and the import asks again inside its commit, because the folder can change between.
//!
//! The check and the read share one window: the target is opened with `O_NOFOLLOW` and confirmed to be a
//! regular file through that same handle, so a path swapped for a link after `symlink_metadata` said regular
//! file cannot send the read down the link. An entry that is not a regular file, a link, or an empty file
//! with no session header is occupied here rather than followed.
use super::ownership::{SessionOwnership, header_session_id, session_ownership};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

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

/// Refuses a session whose id a writable session file of this device already carries under another name or for
/// another folder: a fork's file name begins with the time of its export, so its landing file alone doesn't show
/// that. senpi ends every file name it makes with the id, so only such files are read. `sessions_root` holds the
/// folders of all projects (senpi `refuseSecondSession`, #10114).
pub async fn refuse_second_session(
    target: &Path,
    session_id: &str,
    session_dir: &Path,
    sessions_root: Option<&Path>,
) -> Result<(), String> {
    let mut folders: BTreeSet<PathBuf> = BTreeSet::from([session_dir.to_path_buf()]);
    if let Some(root) = sessions_root {
        for name in names_in(root).await? {
            folders.insert(root.join(name));
        }
    }
    let suffix = format!("_{session_id}.jsonl");
    for folder in folders {
        for name in names_in(&folder).await? {
            if !name.ends_with(&suffix) {
                continue;
            }
            let file = folder.join(&name);
            if file.as_path() == target {
                continue;
            }
            let entries = super::entries(&file).await;
            if header_session_id(&entries) == Some(session_id)
                && session_ownership(&entries) == SessionOwnership::Writable
            {
                return Err(MoveTargetOccupiedError::new(file.display()).to_string());
            }
        }
    }
    Ok(())
}

async fn names_in(folder: &Path) -> Result<Vec<String>, String> {
    let mut entries = match tokio::fs::read_dir(folder).await {
        Ok(entries) => entries,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error.to_string()),
    };
    let mut names = Vec::new();
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|error| error.to_string())?
    {
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    Ok(names)
}

/// Whether a move's landing file is taken. What stands at `target`, without following a link; only "nothing by
/// that name" is free. A link (wherever it leads, even to a sealed copy of this session) or any other entry that is
/// not a regular file keeps the name and is occupied without being read. Any other failure to look is thrown: a
/// place that cannot be looked at is never free. The file is opened directly and its own metadata says whether
/// what the handle stands on is a regular file, so the check and the read share one window: a link swapped in
/// after `symlink_metadata` is not followed here.
pub async fn landing_file(target: &Path, session_id: &str) -> Result<LandingFile, String> {
    let metadata = match tokio::fs::symlink_metadata(target).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(LandingFile::Free),
        Err(error) => return Err(error.to_string()),
    };
    if !metadata.is_file() {
        return Ok(LandingFile::Occupied);
    }
    // The verdict below is read through the handle this step opens, so a path swapped for a link before the
    // open is not followed: on unix an `O_NOFOLLOW` open fails there, and the `entries` read yields nothing,
    // which reads as a non-predecessor and hence occupied. Only a regular file through that handle can be a
    // predecessor.
    let entries = super::entries(target).await;
    Ok(
        if header_session_id(&entries) == Some(session_id)
            && session_ownership(&entries) != SessionOwnership::Writable
        {
            LandingFile::Predecessor
        } else {
            LandingFile::Occupied
        },
    )
}
