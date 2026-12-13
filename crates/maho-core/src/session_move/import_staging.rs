//! Per-attempt staging folders for a move import (senpi#4016).
//!
//! Staging runs outside the move's record lock, and imports of one move overlap when a caller sends the import
//! again while the first still runs; with one folder per move, the second removed what the first was still
//! copying and the first failed the whole move. So an attempt writes, commits from and removes only its own
//! folder, and never reuses what another attempt staged.
use std::path::{Path, PathBuf};

/// The move's staging folder: `<sessionDir>/.move-staging/<moveId>`.
pub fn move_staging_folder(session_dir: &Path, move_id: &str) -> PathBuf {
    session_dir.join(".move-staging").join(move_id)
}

/// Staging is clutter once its attempt ended: a removal that fails never replaces what the import answers.
async fn discard(path: &Path) {
    let _ = tokio::fs::remove_dir_all(path).await;
}

/// Makes this attempt's folder. The move's folder is removed whenever it empties, so it is made again when
/// it is gone.
pub async fn make_attempt_staging(session_dir: &Path, move_id: &str) -> Result<PathBuf, String> {
    let move_folder = move_staging_folder(session_dir, move_id);
    loop {
        tokio::fs::create_dir_all(&move_folder)
            .await
            .map_err(|error| error.to_string())?;
        let attempt = move_folder.join(format!("attempt-{}", uuid::Uuid::new_v4()));
        match tokio::fs::create_dir(&attempt).await {
            Ok(()) => return Ok(attempt),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// Removes this attempt's folder, then the move's folder once it has emptied, so nothing of an attempt outlives it
/// and the move's folder does not linger empty.
pub async fn discard_attempt_staging(staging: &Path, move_folder: &Path) {
    discard(staging).await;
    let _ = tokio::fs::remove_dir(move_folder).await;
}

/// Once this move landed nothing of its staging can land again: what attempts that died left is removed with it. An
/// attempt still staging loses its folder too, and answers the landed session (`import_moved_session`). Only a
/// landed attempt may call this: an attempt that merely ended must discard its own folder (`discard_attempt_staging`).
pub async fn discard_move_staging(session_dir: &Path, move_id: &str) -> Result<(), String> {
    discard(&move_staging_folder(session_dir, move_id)).await;
    Ok(())
}
