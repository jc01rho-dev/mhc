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
use super::ownership::{SESSION_RELEASED, header_session_id};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const FORMAT: u64 = 1;

/// The code the wire returns for an unreadable dropped-input record.
pub const DROPPED_INPUT_RECORD_CODE: &str = "dropped_input_record_invalid";

/// The release's durable copy of queued input a `move` release took out (senpi#6474, senpi#3962).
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
        f.write_str(&self.message)
    }
}

impl std::error::Error for DroppedInputRecordError {}

/// The release attempt that writes a record, and the session it took the input from.
#[derive(Debug, Clone)]
pub struct DroppedInputOwner {
    pub session_id: String,
    pub attempt: String,
}

pub fn dropped_input_record_path(session_file: &Path, move_id: &str) -> Result<PathBuf, String> {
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
        .join(format!("{stem}.{id}.json")))
}

/// Records the queued input the release is about to answer, before the answer can leave.
pub async fn write_dropped_input_record(
    session_file: &Path,
    move_id: &str,
    owner: &DroppedInputOwner,
    texts: &[String],
) -> Result<(), String> {
    let target = dropped_input_record_path(session_file, move_id)?;
    let staging = {
        let mut s = target.clone().into_os_string();
        s.push(format!(".partial-{}", std::process::id()));
        PathBuf::from(s)
    };
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| e.to_string())?;
    }
    let body = format!("{}\n", serde_json::to_string_pretty(&json!({"format": FORMAT, "moveId": move_id, "sessionId": owner.session_id, "attempt": owner.attempt, "userMessages": texts})).map_err(|e| e.to_string())?);
    match tokio::fs::write(&staging, body).await {
        Ok(()) => match tokio::fs::rename(&staging, &target).await {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = tokio::fs::remove_file(&staging).await;
                Err(e.to_string())
            }
        },
        Err(e) => {
            let _ = tokio::fs::remove_file(&staging).await;
            Err(e.to_string())
        }
    }
}

/// The queued input this session's sealed release of `move_id` recorded, in order: nothing when no seal names the
/// attempt that wrote the record. A record that is owed but cannot be read refuses the caller, since losing it
/// silently is not an option.
pub async fn read_dropped_input_record(
    session_file: &Path,
    move_id: &str,
) -> Result<Vec<String>, DroppedInputRecordError> {
    let entries = super::entries(session_file).await;
    let session_id = match header_session_id(&entries) {
        Some(id) => id.to_owned(),
        None => return Ok(Vec::new()),
    };
    let attempt = match sealed_attempt(&entries, move_id) {
        Some(a) => a,
        None => return Ok(Vec::new()),
    };
    let path = dropped_input_record_path(session_file, move_id)
        .map_err(|e| DroppedInputRecordError::unreadable(e))?;
    let raw_text = match tokio::fs::read_to_string(&path).await {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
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

pub async fn remove_dropped_input_record(session_file: &Path, move_id: &str) -> Result<(), String> {
    let path = dropped_input_record_path(session_file, move_id)?;
    match tokio::fs::remove_file(&path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}
