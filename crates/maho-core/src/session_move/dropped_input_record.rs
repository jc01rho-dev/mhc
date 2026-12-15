//! The release's durable copy of the queued input a `move` release took out of the session (senpi#6474, senpi#3962):
//! until the export writes its manifest, the release's answer is that input's only other copy, and an answer the
//! caller never received, or an export that fails before its manifest, would leave `finish` nothing to re-queue.
//!
//! The record belongs to one session file and one release attempt. It is written before the seal, under the attempt
//! the release is about to seal, and counts only while that session's own `session_released` entry for the move names
//! that attempt. A release refused before its seal hands the input back in its refusal, and the record it may have
//! written names an attempt no seal names, so the input has exactly one owner whichever way the release ends.
use super::bundle::parse_move_id;
use super::extension_state::{MOVE_STATE, sealed_attempt};
use super::ownership::header_session_id;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

const FORMAT: u64 = 1;

/// The code the wire returns for an unreadable dropped-input record.
pub const DROPPED_INPUT_RECORD_CODE: &str = "dropped_input_record_invalid";

/// An unreadable dropped-input record: the wire code and a safe message.
#[derive(Debug, Clone)]
pub struct DroppedInputRecordError {
    pub code: &'static str,
    pub message: String,
}

impl DroppedInputRecordError {
    fn unreadable(detail: impl Into<String>) -> Self {
        Self {
            code: DROPPED_INPUT_RECORD_CODE,
            message: format!(
                "The record of the queued input this move took out is unreadable ({}); it was not re-queued.",
                detail.into()
            ),
        }
    }
}

impl std::fmt::Display for DroppedInputRecordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for DroppedInputRecordError {}

/// The release attempt that writes a record, and the session it took the input from.
#[derive(Debug, Clone)]
pub struct DroppedInputOwner {
    pub session_id: String,
    pub attempt: String,
}

pub fn dropped_input_record_path(
    session_file: &Path,
    move_id: &str,
    attempt: &str,
) -> Result<PathBuf, String> {
    let id = parse_move_id(&json!(move_id)).map_err(|e| e.to_string())?;
    let stem = session_file
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy();
    Ok(session_file
        .parent()
        .unwrap_or(Path::new("."))
        .join(MOVE_STATE)
        .join("dropped")
        .join(format!("{stem}.{id}.{attempt}.json")))
}

/// How many queued messages the seal for `move_id` says it owes, read from the seal entry. `0` when the seal is
/// absent or does not carry the count, so a missing record can only be refused when the seal asserts input was owed.
pub fn sealed_owed_input(entries: &[Value], move_id: &str) -> usize {
    entries
        .iter()
        .rev()
        .find(|entry| {
            entry["type"] == "custom"
                && entry["customType"] == "session_released"
                && entry["data"]["reason"] == "move"
                && entry["data"]["move_id"] == move_id
        })
        .and_then(|entry| entry["data"].get("dropped_user_message_count"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize
}

/// Records the queued input the release is about to answer, before the answer can leave.
pub async fn write_dropped_input_record(
    session_file: &Path,
    move_id: &str,
    owner: &DroppedInputOwner,
    texts: &[String],
) -> Result<(), String> {
    if texts.is_empty() {
        return Ok(());
    }
    let target = dropped_input_record_path(session_file, move_id, &owner.attempt)?;
    let staging = {
        let mut s = target.clone().into_os_string();
        s.push(format!(
            ".partial-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        PathBuf::from(s)
    };
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| e.to_string())?;
    }
    let body = format!(
        "{}\n",
        serde_json::to_string_pretty(&json!({
            "format": FORMAT,
            "moveId": move_id,
            "sessionId": owner.session_id,
            "attempt": owner.attempt,
            "userMessages": texts
        }))
        .map_err(|e| e.to_string())?
    );
    let mut file = tokio::fs::File::create(&staging)
        .await
        .map_err(|e| e.to_string())?;
    file.write_all(body.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    file.sync_all().await.map_err(|e| e.to_string())?;
    drop(file);
    match tokio::fs::rename(&staging, &target).await {
        Ok(()) => {}
        Err(e) => {
            let _ = tokio::fs::remove_file(&staging).await;
            return Err(e.to_string());
        }
    }
    if let Some(parent) = target.parent() {
        if let Ok(dir) = tokio::fs::File::open(parent).await {
            let _ = dir.sync_all().await;
        }
    }
    Ok(())
}

/// The queued input this session's sealed release of `move_id` recorded, in order: nothing when no seal names the
/// attempt that wrote the record. A record that is owed but cannot be read refuses the caller, since losing it
/// silently is not an option.
pub async fn read_dropped_input_record(
    session_file: &Path,
    move_id: &str,
) -> Result<Vec<String>, DroppedInputRecordError> {
    let entries = super::entries(session_file).await;
    read_dropped_input_record_for(session_file, move_id, &entries).await
}

/// Same read, against entries the caller already loaded (the release path reads the file once).
pub async fn read_dropped_input_record_for(
    session_file: &Path,
    move_id: &str,
    entries: &[Value],
) -> Result<Vec<String>, DroppedInputRecordError> {
    let session_id = match header_session_id(entries) {
        Some(id) => id.to_owned(),
        None => return Ok(Vec::new()),
    };
    let attempt = match sealed_attempt(entries, move_id) {
        Some(a) => a,
        None => return Ok(Vec::new()),
    };
    let already_requeued = entries.iter().any(|e| {
        e.get("customType").and_then(Value::as_str) == Some("pending_input_transition")
            && e.get("data")
                .and_then(|d| d.get("input"))
                .and_then(|i| i.get("clientMessageId"))
                .and_then(Value::as_str)
                .map(|s| s.starts_with(&format!("move:{move_id}:")))
                .unwrap_or(false)
    });
    let owed = if already_requeued {
        0
    } else {
        sealed_owed_input(entries, move_id)
    };
    let path = dropped_input_record_path(session_file, move_id, &attempt)
        .map_err(DroppedInputRecordError::unreadable)?;
    let raw_text = match tokio::fs::read_to_string(&path).await {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if owed > 0 {
                return Err(DroppedInputRecordError::unreadable(format!(
                    "the seal records {owed} queued messages but its dropped-input record is missing"
                )));
            }
            return Ok(Vec::new());
        }
        Err(e) => return Err(DroppedInputRecordError::unreadable(e.to_string())),
    };
    let raw: Value = match serde_json::from_str(&raw_text) {
        Ok(v) => v,
        Err(e) => return Err(DroppedInputRecordError::unreadable(e.to_string())),
    };
    if !raw.is_object() {
        return Err(DroppedInputRecordError::unreadable(
            "the record is not an object",
        ));
    }
    if raw.get("format").and_then(Value::as_u64) != Some(FORMAT) {
        return Err(DroppedInputRecordError::unreadable(format!(
            "unknown record format {}",
            raw.get("format").map(|v| v.to_string()).unwrap_or_default()
        )));
    }
    if raw.get("sessionId").and_then(Value::as_str) != Some(session_id.as_str())
        || raw.get("attempt").and_then(Value::as_str) != Some(attempt.as_str())
    {
        if owed > 0 {
            return Err(DroppedInputRecordError::unreadable(
                "the record does not belong to the sealed attempt",
            ));
        }
        return Ok(Vec::new());
    }
    let messages = raw.get("userMessages");
    match messages {
        Some(Value::Array(items)) if items.iter().all(|m| m.is_string()) => Ok(items
            .iter()
            .filter_map(|m| m.as_str().map(str::to_owned))
            .collect()),
        _ => Err(DroppedInputRecordError::unreadable(
            "malformed queued input",
        )),
    }
}

pub async fn remove_dropped_input_record(
    session_file: &Path,
    move_id: &str,
    attempt: Option<&str>,
) -> Result<(), String> {
    if let Some(a) = attempt {
        let path = dropped_input_record_path(session_file, move_id, a)?;
        return remove_one(&path).await;
    }
    // Best-effort: remove any record for this move, whatever attempt it names.
    let dir = session_file
        .parent()
        .unwrap_or(Path::new("."))
        .join(MOVE_STATE)
        .join("dropped");
    if let Ok(mut entries) = tokio::fs::read_dir(&dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            let id = parse_move_id(&json!(move_id)).map_err(|e| e.to_string())?;
            if name.starts_with(&format!(
                "{}.{}.",
                session_file
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy(),
                id
            )) && name.ends_with(".json")
            {
                let _ = remove_one(&entry.path()).await;
            }
        }
    }
    Ok(())
}

async fn remove_one(path: &Path) -> Result<(), String> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}
