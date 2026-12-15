//! Sender finalization, including receiver revocation and stable-id input recovery.
use super::bundle::parse_plain_id;
use super::move_ledger::MoveStatus;
use super::move_steps::{MoveStep, move_step};
use super::ownership::*;
use serde_json::json;
use std::path::Path;
pub struct FinishMoveOptions<'a> {
    pub session_file: &'a Path,
    pub bundle_dir: &'a Path,
    pub move_id: &'a str,
    pub answer: &'a MoveStatus,
    pub guard: Option<super::session_lock::MoveGuard<'a>>,
}
/// `held_this_move`: the session file holds an entry for this move of its own session (only a held file is cleaned up).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FinishOutcome {
    pub held_this_move: bool,
}
pub async fn finish_move(options: FinishMoveOptions<'_>) -> Result<FinishOutcome, String> {
    super::session_lock::with_session_move_lock(
        options.session_file,
        settle_move(&options),
        options.guard,
    )
    .await
}
async fn settle_move(options: &FinishMoveOptions<'_>) -> Result<FinishOutcome, String> {
    let FinishMoveOptions {
        session_file,
        bundle_dir,
        move_id,
        answer,
        ..
    } = options;
    if super::path_exists(bundle_dir).await {
        // An export that failed before its manifest leaves a bundle directory with nothing to read; the record is
        // then the only copy of the input this move took, so a missing or unreadable manifest is not a reason to
        // fail here (senpi#7262).
        if let Ok(manifest) = super::bundle::read_manifest(bundle_dir) {
            if manifest.move_id != *move_id {
                return Err(format!(
                    "move_mismatch: the kept bundle belongs to {} not {move_id}",
                    manifest.move_id
                ));
            }
        }
    }
    let entries = super::entries(session_file).await;
    let owner = match session_ownership(&entries) {
        SessionOwnership::Writable => {
            if !held_by_move(&entries, move_id) {
                return Ok(FinishOutcome {
                    held_this_move: false,
                });
            }
            if entries.iter().any(|e| {
                e["type"] == "custom"
                    && e["customType"] == SESSION_RECLAIMED
                    && e["data"]["move_id"] == *move_id
            }) {
                requeue_dropped_input(session_file, bundle_dir, move_id).await?;
            }
            discard_move_files(session_file, bundle_dir, move_id).await?;
            return Ok(FinishOutcome {
                held_this_move: true,
            });
        }
        SessionOwnership::Refused(owner) => owner,
    };
    if owner.move_id != *move_id {
        return Err(format!(
            "move_mismatch: session belongs to {} not {move_id}",
            owner.move_id
        ));
    }
    if !held_by_move(&entries, move_id) {
        return Ok(FinishOutcome {
            held_this_move: false,
        });
    }
    if owner.state == RefusedState::Moved {
        if matches!(answer, MoveStatus::AcceptedRevoked) {
            return Err(format!(
                "move_already_moved: receiver revoked {move_id}, but this session was already marked moved; no copy is writable"
            ));
        }
        discard_move_files(session_file, bundle_dir, move_id).await?;
        return Ok(FinishOutcome {
            held_this_move: true,
        });
    }
    if matches!(answer, MoveStatus::Receiving) {
        return Ok(FinishOutcome {
            held_this_move: true,
        });
    }
    // Both sealing paths validated this id before `session_released` (senpi#3662); a header that lost it since is
    // refused before any entry names the session (senpi#3680).
    let session_id = parse_plain_id(
        &serde_json::json!(header_session_id(&entries)),
        "session id",
    )
    .map_err(|error| error.to_string())?;
    match answer {
        MoveStatus::Receiving => return Ok(FinishOutcome { held_this_move: true }),
        MoveStatus::Accepted => {
            super::append_custom(session_file, SESSION_MOVED, json!({"move_id":move_id,"session_id":session_id,"target":owner.target,"moved_at":crate::session_manager::now_iso_millis()})).await?;
            move_step(MoveStep::FinishRecorded)?;
        },
        MoveStatus::AcceptedRevoked => take_back(session_file, bundle_dir, json!({"move_id":move_id,"session_id":session_id,"reason":"revoked"})).await?,
        MoveStatus::Declined { reason } => take_back(session_file, bundle_dir, json!({"move_id":move_id,"session_id":session_id,"reason":"declined","detail":reason.as_str()})).await?,
        MoveStatus::Failed { reason } => take_back(session_file, bundle_dir, json!({"move_id":move_id,"session_id":session_id,"reason":"failed","detail":reason.as_str()})).await?,
    }
    move_step(MoveStep::FinishRequeued)?;
    discard_move_files(session_file, bundle_dir, move_id).await?;
    Ok(FinishOutcome {
        held_this_move: true,
    })
}
/// Any ownership entry for `move_id` that belongs to the file's own session (an inherited one names another session).
/// Fail-closed before a destructive cleanup: both ids must be present and equal (upstream also accepts a missing id;
/// this port does not, because `export` always records `session_id` on the release entry).
fn held_by_move(entries: &[serde_json::Value], move_id: &str) -> bool {
    let own = header_session_id(entries);
    entries.iter().any(|entry| {
        if entry.get("type").and_then(serde_json::Value::as_str) != Some("custom")
            || !is_ownership_entry_type(entry.get("customType").and_then(serde_json::Value::as_str))
        {
            return false;
        }
        let data = entry.get("data");
        if data
            .and_then(|value| value.get("move_id"))
            .and_then(serde_json::Value::as_str)
            != Some(move_id)
        {
            return false;
        }
        let named = data
            .and_then(|value| value.get("session_id"))
            .and_then(serde_json::Value::as_str);
        matches!((named, own), (Some(named), Some(own)) if named == own)
    })
}
async fn take_back(file: &Path, bundle: &Path, mut data: serde_json::Value) -> Result<(), String> {
    data["reclaimed_at"] = json!(crate::session_manager::now_iso_millis());
    super::append_custom(file, SESSION_RECLAIMED, data.clone()).await?;
    move_step(MoveStep::FinishRecorded)?;
    let move_id = data["move_id"].as_str().unwrap_or_default();
    requeue_dropped_input(file, bundle, move_id).await
}
async fn discard_move_files(file: &Path, bundle: &Path, move_id: &str) -> Result<(), String> {
    super::remove(bundle).await?;
    super::remove(&super::extension_state::outgoing_state_dir(file, move_id)?).await?;
    super::dropped_input_record::remove_dropped_input_record(file, move_id, None).await
}
pub async fn requeue_dropped_input(
    file: &Path,
    bundle: &Path,
    move_id: &str,
) -> Result<(), String> {
    if super::path_exists(bundle).await {
        if let Ok(manifest) = super::bundle::read_manifest(bundle) {
            let recorded =
                super::dropped_input_record::read_dropped_input_record(file, &manifest.move_id)
                    .await
                    .map_err(|e| e.to_string())?;
            if !recorded.is_empty() {
                super::requeue::requeue_input(file, &manifest.move_id, &recorded).await?;
                return Ok(());
            }
            super::requeue::requeue_input(file, &manifest.move_id, &manifest.dropped_user_messages)
                .await?;
            return Ok(());
        }
    }
    // Bundle missing or unreadable: reclaim only this move's recorded input (senpi#7262). The move_id comes
    // from the caller so a stale seal for another move never hands its messages back to this session.
    let recorded = super::dropped_input_record::read_dropped_input_record(file, move_id)
        .await
        .map_err(|e| e.to_string())?;
    super::requeue::requeue_input(file, move_id, &recorded).await
}
