//! Copies a session file into a new session under a caller-chosen id (senpi `core/session-move/copy.ts`,
//! senpi#5889), so work can go on from a session that is read-only here: one that moved away, or a copy sealed by
//! `revoke`. The copy's header carries the new id, so the ownership entries it inherits name the old session and no
//! longer apply (`ownership.rs`): the copy is writable. The source is only read.
use super::ownership::{header_session_id, ownership_session_ids};
use crate::session_manager::{NewSessionOptions, SessionManager, session_file_name_id};
use serde_json::Value;
use std::path::Path;

/// The copy's folder, given the source header's working directory.
pub type SessionDirFor<'a> = &'a (dyn Fn(&str) -> String + Send + Sync);

pub struct CopySessionOptions<'a> {
    pub source_file: &'a Path,
    pub session_id: &'a str,
    pub session_dir: SessionDirFor<'a>,
}

/// The new session a copy wrote (senpi `{ session_id, session_path }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopiedSession {
    pub session_id: String,
    pub session_path: String,
}

async fn id_taken(dir: &Path, session_id: &str) -> Result<bool, String> {
    let mut names = match tokio::fs::read_dir(dir).await {
        Ok(names) => names,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.to_string()),
    };
    while let Some(name) = names
        .next_entry()
        .await
        .map_err(|error| error.to_string())?
    {
        if session_file_name_id(&name.file_name().to_string_lossy()).as_deref() == Some(session_id)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// senpi `copySessionAs`. Refusals carry their wire code first (`invalid_move_request: ...`,
/// `move_target_occupied: ...`); in both cases nothing is written.
pub async fn copy_session_as(options: CopySessionOptions<'_>) -> Result<CopiedSession, String> {
    let entries = super::entries(options.source_file).await;
    let cwd = entries
        .iter()
        .find(|entry| entry.get("type").and_then(Value::as_str) == Some("session"))
        .and_then(|header| header.get("cwd"))
        .and_then(Value::as_str)
        .filter(|cwd| !cwd.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            format!(
                "The session at {} has no working directory in its header.",
                options.source_file.display()
            )
        })?;
    if header_session_id(&entries) == Some(options.session_id) {
        return Err("invalid_move_request: The copy needs a new session id: under the source's own id it would stay read-only.".to_owned());
    }
    // The source may itself be a copy: its inherited ownership entries name older ids, and a copy under one of those
    // ids would make them apply again, so the copy would refuse every write (senpi#5930).
    if ownership_session_ids(&entries).contains(options.session_id) {
        return Err("invalid_move_request: The copy needs a new session id: that id is named by an ownership entry the source inherited, so the copy would stay read-only under it.".to_owned());
    }
    let dir = (options.session_dir)(&cwd);
    let key = format!("session-copy:{dir}:{}", options.session_id);
    crate::session_sidecar_store::serialize_by_key(&key, async {
        if id_taken(Path::new(&dir), options.session_id).await? {
            return Err(format!(
                "move_target_occupied: A session with id {} already exists in {dir}. Copy under another id.",
                options.session_id
            ));
        }
        let (source, target, session_id) = (
            options.source_file.to_string_lossy().into_owned(),
            dir.clone(),
            options.session_id.to_owned(),
        );
        // `forkFrom` writes synchronously; the move path never blocks the runtime on file I/O.
        let session_path = tokio::task::spawn_blocking(move || {
            let mut copy = SessionManager::fork_from(
                &source,
                &cwd,
                Some(&target),
                Some(NewSessionOptions {
                    id: Some(session_id),
                    ..Default::default()
                }),
            )?;
            let session_path = copy.session_file().map(str::to_owned);
            // `fork_from` registered this manager as the copy's writer and holds its file; both must go, or a
            // later open of the copy in this process finds it taken.
            copy.dispose();
            Ok::<_, String>(session_path)
        })
        .await
        .map_err(|error| error.to_string())??
        .ok_or_else(|| "The copy was created without a session file.".to_owned())?;
        Ok(CopiedSession {
            session_id: options.session_id.to_owned(),
            session_path,
        })
    })
    .await
}
