//! Per-attempt extension state capture and redeliverable restoration.
use super::bundle::{is_plain_id_str, parse_move_id};
use super::landing_target::{EVERY_FOLDING, folded_name};
use super::ownership::{SESSION_MOVED_IN, SESSION_RELEASED};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
pub const EXTENSION_STATE_PAYLOAD: &str = "extension-state";
pub const MOVED_STATE_RESTORED: &str = "session_move_state_restored";
pub const STATE_ATTEMPT_FIELD: &str = "state_attempt";
pub const MOVE_STATE: &str = ".move-state";
fn new_attempt() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_owned()
}
fn checked(id: &str) -> Result<String, String> {
    parse_move_id(&json!(id)).map_err(|e| e.to_string())
}
pub fn outgoing_state_dir(file: &Path, move_id: &str) -> Result<PathBuf, String> {
    Ok(file
        .parent()
        .unwrap_or(Path::new("."))
        .join(".move-state/out")
        .join(checked(move_id)?))
}
pub fn moved_state_dir(file: &Path, move_id: &str) -> Result<PathBuf, String> {
    Ok(file
        .parent()
        .unwrap_or(Path::new("."))
        .join(".move-state/in")
        .join(format!(
            "{}.{}",
            file.file_stem().unwrap_or_default().to_string_lossy(),
            checked(move_id)?
        )))
}
pub fn sealed_attempt(entries: &[Value], move_id: &str) -> Option<String> {
    entries
        .iter()
        .rev()
        .find(|entry| {
            entry["type"] == "custom"
                && entry["customType"] == SESSION_RELEASED
                && entry["data"]["move_id"] == move_id
        })
        .and_then(|entry| entry["data"][STATE_ATTEMPT_FIELD].as_str())
        .filter(|id| super::bundle::is_plain_id_str(id))
        .map(str::to_owned)
}
pub async fn sealed_outgoing_state_dir(
    file: &Path,
    move_id: &str,
) -> Result<Option<PathBuf>, String> {
    let root = outgoing_state_dir(file, move_id)?;
    Ok(sealed_attempt(&super::entries(file).await, move_id).map(|attempt| root.join(attempt)))
}
#[derive(Debug, Clone)]
pub struct OutgoingState {
    pub attempt: String,
    pub dir: PathBuf,
}
pub async fn prepare_outgoing_state(file: &Path, move_id: &str) -> Result<OutgoingState, String> {
    let root = outgoing_state_dir(file, move_id)?;
    let sealed = sealed_attempt(&super::entries(file).await, move_id);
    if super::path_exists(&root).await {
        let mut entries = tokio::fs::read_dir(&root)
            .await
            .map_err(|e| e.to_string())?;
        while let Some(entry) = entries.next_entry().await.map_err(|e| e.to_string())? {
            if Some(entry.file_name().to_string_lossy().as_ref()) != sealed.as_deref() {
                super::remove(&entry.path()).await?;
            }
        }
    }
    let attempt = new_attempt();
    let dir = root.join(&attempt);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| e.to_string())?;
    Ok(OutgoingState { attempt, dir })
}
#[derive(Debug, Clone)]
pub struct PendingMovedState {
    pub move_id: String,
    pub dir: PathBuf,
}
pub(crate) fn fold_malformed_move_id(malformed: &mut bool, entry: &Value) {
    if entry.get("type").and_then(Value::as_str) != Some("custom")
        || entry.get("customType").and_then(Value::as_str) != Some(SESSION_MOVED_IN)
    {
        return;
    }
    *malformed = entry
        .get("data")
        .and_then(|data| data.get("move_id"))
        .and_then(Value::as_str)
        .is_some_and(|id| !is_plain_id_str(id));
}

async fn may_have_incoming_state(session_file: &Path) -> bool {
    let Some(session_dir) = session_file.parent() else {
        return true;
    };
    let root = session_dir.join(MOVE_STATE).join("in");
    let stem = session_file
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let prefix = folded_name(&format!("{stem}."), EVERY_FOLDING);
    let mut entries = match tokio::fs::read_dir(&root).await {
        Ok(entries) => entries,
        Err(error) => {
            return !matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            );
        }
    };
    loop {
        match entries.next_entry().await {
            Ok(Some(entry)) => {
                let name = entry.file_name().to_string_lossy().into_owned();
                if folded_name(&name, EVERY_FOLDING).starts_with(&prefix) {
                    return true;
                }
            }
            Ok(None) => return false,
            Err(_) => return true,
        }
    }
}

pub async fn pending_moved_state(file: &Path) -> Result<Option<PendingMovedState>, String> {
    if !super::path_exists(file).await {
        return Ok(None);
    }
    let entries = super::entries(file).await;
    let Some(move_id) = entries
        .iter()
        .rev()
        .find(|entry| entry["type"] == "custom" && entry["customType"] == SESSION_MOVED_IN)
        .and_then(|entry| entry["data"]["move_id"].as_str())
    else {
        return Ok(None);
    };
    if entries.iter().any(|entry| {
        entry["type"] == "custom"
            && entry["customType"] == MOVED_STATE_RESTORED
            && entry["data"]["move_id"] == move_id
    }) {
        return Ok(None);
    }
    let dir = moved_state_dir(file, move_id)?;
    Ok(super::path_exists(&dir).await.then(|| PendingMovedState {
        move_id: move_id.into(),
        dir,
    }))
}
#[derive(Debug, Clone)]
pub struct MovedStateDelivery {
    pub move_id: String,
    pub dir: PathBuf,
    pub redelivered: bool,
}
/// With nothing pending, every delivery folder of this session is dead: a handler that outlived its attempt may have
/// recreated a copy there after the state was restored. Only this session's folders go; `.move-state` is shared by
/// every session in the directory (senpi#3987). Cleanup is best-effort: a corrupt or unreadable residue never
/// blocks the session from opening, and a folder is removed only when its name is `<stem>.<moveId>` — the exact
/// shape `moved_state_dir` mints — never a sibling session whose stem merely shares this prefix. Stems and move ids
/// may both hold dots, so `foo.bar.m1` reads as session `foo` + move id `bar.m1` and as session `foo.bar` + move id
/// `m1`: a folder is left alone when a sibling session file `<stem>.<head>.jsonl` exists for any dotted head of the
/// remainder, because that session may still be waiting for the state inside it.
async fn remove_dead_deliveries(file: &Path) -> Result<(), String> {
    let session_dir = file.parent().unwrap_or(Path::new("."));
    let root = session_dir.join(".move-state/delivery");
    let Ok(mut entries) = tokio::fs::read_dir(&root).await else {
        return Ok(());
    };
    let stem = file
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(move_id) = name.strip_prefix(&format!("{stem}.")) else {
            continue;
        };
        if move_id.is_empty() || move_id.contains('/') || move_id.contains('\\') {
            continue;
        }
        let mut sibling_owned = false;
        for (dot, _) in move_id.match_indices('.') {
            let sibling = session_dir.join(format!("{stem}.{}.jsonl", &move_id[..dot]));
            if super::path_exists(&sibling).await {
                sibling_owned = true;
                break;
            }
        }
        if sibling_owned {
            continue;
        }
        let _ = super::remove(&entry.path()).await;
    }
    Ok(())
}
pub async fn restore_moved_state<F, Fut>(file: &Path, deliver: F) -> Result<(), String>
where
    F: FnOnce(MovedStateDelivery) -> Fut,
    Fut: std::future::Future<Output = Result<bool, String>>,
{
    restore_moved_state_with(file, None, deliver, |data| async move {
        super::append_custom(file, MOVED_STATE_RESTORED, data).await
    })
    .await
}

/// `restore_moved_state` with the caller's own (synchronous) restored mark, e.g. the live session manager.
pub async fn restore_moved_state_with_mark<F, Fut, Mark>(
    file: &Path,
    malformed_move_id: Option<bool>,
    deliver: F,
    mark: Mark,
) -> Result<(), String>
where
    F: FnOnce(MovedStateDelivery) -> Fut,
    Fut: std::future::Future<Output = Result<bool, String>>,
    Mark: FnOnce(Value) -> Result<(), String>,
{
    restore_moved_state_with(file, malformed_move_id, deliver, |data| {
        std::future::ready(mark(data))
    })
    .await
}

async fn restore_moved_state_with<F, Fut, Mark, MarkFut>(
    file: &Path,
    malformed_move_id: Option<bool>,
    deliver: F,
    mark: Mark,
) -> Result<(), String>
where
    F: FnOnce(MovedStateDelivery) -> Fut,
    Fut: std::future::Future<Output = Result<bool, String>>,
    Mark: FnOnce(Value) -> MarkFut,
    MarkFut: std::future::Future<Output = Result<(), String>>,
{
    let check_file = malformed_move_id != Some(false) || may_have_incoming_state(file).await;
    let pending = if check_file {
        pending_moved_state(file).await?
    } else {
        None
    };
    let Some(pending) = pending else {
        return remove_dead_deliveries(file).await;
    };
    let bookkeeping = pending
        .dir
        .parent()
        .and_then(Path::parent)
        .ok_or("invalid moved state path")?
        .join("delivery")
        .join(pending.dir.file_name().ok_or("invalid moved state name")?);
    let marker = bookkeeping.join("delivered");
    let redelivered = super::path_exists(&marker).await;
    if super::path_exists(&bookkeeping).await {
        let mut entries = tokio::fs::read_dir(&bookkeeping)
            .await
            .map_err(|e| e.to_string())?;
        while let Some(entry) = entries.next_entry().await.map_err(|e| e.to_string())? {
            if entry.file_name().to_string_lossy().starts_with("attempt-") {
                super::remove(&entry.path()).await?;
            }
        }
    }
    tokio::fs::create_dir_all(&bookkeeping)
        .await
        .map_err(|e| e.to_string())?;
    let copy = bookkeeping.join(format!("attempt-{}", new_attempt()));
    let copied: Result<(), String> = async {
        tokio::fs::create_dir_all(&copy)
            .await
            .map_err(|e| e.to_string())?;
        for from in super::files_under(&pending.dir).await? {
            super::copy(
                &from,
                &copy.join(from.strip_prefix(&pending.dir).map_err(|e| e.to_string())?),
            )
            .await?;
        }
        Ok(())
    }
    .await;
    if let Err(error) = copied {
        let _ = super::remove(&copy).await;
        return Err(error);
    }
    // Only a copy a handler can actually see counts as a delivery (senpi#3987).
    tokio::fs::write(marker, "")
        .await
        .map_err(|e| e.to_string())?;
    let result = deliver(MovedStateDelivery {
        move_id: pending.move_id.clone(),
        dir: copy.clone(),
        redelivered,
    })
    .await;
    super::remove(&copy).await?;
    if !result? {
        return Ok(());
    }
    mark(json!({"move_id":pending.move_id,"restored_at":crate::session_manager::now_iso_millis()}))
        .await?;
    super::remove(&pending.dir).await?;
    super::remove(&bookkeeping).await
}
