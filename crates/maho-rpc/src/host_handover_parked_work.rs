//! Which parked sessions a host reopens by itself, asked without a host (senpi `host-handover-parked-work.ts`,
//! senpi#9728). A killed host leaves its retained sessions in `handover-parked/`, and the next host on the socket
//! reopens those with work to resume. Until that host starts, nothing runs behind the directory, so `host gc` asks
//! here before it removes one.
//!
//! Reading only: a corrupt record is the restore's to drop, never gc's.
use crate::host_handover_parked::{HandoverParkedEntry, handover_parked_dir};
use crate::host_handover_resume_fact::ParkClassifier;
use serde_json::Value;
use std::path::Path;

/// How long a dead endpoint is kept for its parked work: 7 days after the record or its session file last changed. A
/// record is written when the session opens, so its own time alone would drop work a host killed a minute ago had been
/// on for a week. Past the horizon the transcript stays; only the automatic pick-up ends (senpi#7564).
pub const PARKED_WORK_HORIZON_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// `task_status` values after which a parked session is never reopened.
pub const TERMINAL_TASK_STATUSES: [&str; 6] = [
    "completed",
    "cancelled",
    "error",
    "failed",
    "lost",
    "interrupted",
];

/// The terminal `task_status` of an entry: its own overlay key wins, else the session context's.
pub fn ended_task_status(entry: &HandoverParkedEntry) -> Option<&str> {
    let status = match entry
        .context_overlay
        .as_ref()
        .and_then(Value::as_object)
        .filter(|overlay| overlay.contains_key("task_status"))
    {
        Some(overlay) => overlay.get("task_status"),
        None => entry
            .session_context
            .as_ref()
            .and_then(|context| context.get("task_status")),
    }
    .and_then(Value::as_str)?;
    TERMINAL_TASK_STATUSES.contains(&status).then_some(status)
}

/// senpi#7426 `servedWhenHostEnded`: only a park written while its session was loaded (`live`, senpi#7020) counts as
/// this watch's to reopen; an absent flag is a plain park (an idle sweep's, an unload's, an older host's) and stays
/// this generation and every later one until a client opens or prompts it.
pub fn served_when_host_ended(entry: &HandoverParkedEntry) -> bool {
    entry.live == Some(true)
}

fn is_missing(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// The file's modification time in milliseconds, or `None` when there is no such file.
fn changed_at(path: &Path) -> std::io::Result<Option<i64>> {
    match std::fs::metadata(path) {
        Ok(metadata) => {
            let modified = metadata.modified()?;
            Ok(Some(
                modified
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
                    .unwrap_or(0),
            ))
        }
        Err(error) if is_missing(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The entry, or `None` for one this version cannot read: another version may.
fn parse(text: &str) -> Option<HandoverParkedEntry> {
    let value: Value = serde_json::from_str(text).ok()?;
    crate::host_handover_parked::parse_entry(&value)
}

/// Whether a park of `daemon_dir` has work a next host would resume. What cannot be read counts as work.
pub async fn holds_parked_work(daemon_dir: &Path, now_ms: i64) -> bool {
    let dir = handover_parked_dir(daemon_dir);
    let listing = match std::fs::read_dir(&dir) {
        Ok(listing) => listing,
        Err(error) => return !is_missing(&error),
    };
    let mut files = Vec::new();
    for entry in listing {
        match entry {
            Ok(item) => {
                let path = item.path();
                if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
                    files.push(path);
                }
            }
            Err(error) => {
                if !is_missing(&error) {
                    return true;
                }
            }
        }
    }
    // `<agentDir>/rpc-host-daemon/<endpoint>`
    let agent_dir = daemon_dir
        .parent()
        .and_then(Path::parent)
        .filter(|path| !path.as_os_str().is_empty());
    let mut classify = ParkClassifier::new(agent_dir);
    for file in &files {
        if is_work(file, agent_dir, &mut classify, now_ms) {
            return true;
        }
    }
    false
}

fn is_work(
    file: &Path,
    agent_dir: Option<&Path>,
    classify: &mut ParkClassifier,
    now_ms: i64,
) -> bool {
    is_work_result(file, agent_dir, classify, now_ms).unwrap_or(true)
}

fn is_work_result(
    file: &Path,
    agent_dir: Option<&Path>,
    classify: &mut ParkClassifier,
    now_ms: i64,
) -> std::io::Result<bool> {
    let Some(recorded_at) = changed_at(file)? else {
        return Ok(false);
    };
    let oldest = now_ms - PARKED_WORK_HORIZON_MS;
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if is_missing(&error) => return Ok(false),
        Err(error) => return Err(error),
    };
    let entry = parse(&String::from_utf8_lossy(&bytes));
    let Some(entry) = entry else {
        return Ok(recorded_at >= oldest);
    };
    if !served_when_host_ended(&entry) || ended_task_status(&entry).is_some() {
        return Ok(false);
    }
    // The restore counts a file behind an unmounted automount as gone; looking at it here would mount it.
    if maho_machine_ops::automount_trigger_path_sync(entry.session_path.as_str()).is_some() {
        return Ok(false);
    }
    let Some(written_at) = changed_at(Path::new(&entry.session_path))? else {
        return Ok(false);
    };
    if recorded_at.max(written_at) < oldest {
        return Ok(false);
    }
    let id = maho_core::session_retirement::session_id_from_file(&entry.session_path)
        .or_else(|| entry.durable_session_id.clone());
    if let (Some(agent_dir), Some(id)) = (agent_dir, &id) {
        match maho_core::session_retirement::read_session_retirement(agent_dir, id) {
            Ok(Some(_)) => return Ok(false),
            Ok(None) => {}
            Err(_) => return Ok(true),
        }
    }
    let identity = file.to_string_lossy();
    Ok(classify
        .classify(&entry.session_path, id.as_deref(), &identity)
        .resumes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn endpoint_dir(temp: &Path) -> std::path::PathBuf {
        let dir = temp.join("rpc-host-daemon").join("endpoint");
        std::fs::create_dir_all(dir.join("handover-parked")).unwrap();
        dir
    }

    fn write_park(dir: &Path, name: &str, value: &Value) -> std::path::PathBuf {
        let file = dir.join("handover-parked").join(format!("{name}.json"));
        std::fs::write(&file, serde_json::to_string(value).unwrap()).unwrap();
        file
    }

    fn live_park(session_path: &str) -> Value {
        json!({
            "sessionPath": session_path,
            "retainOnDisconnect": false,
            "durableSessionId": "d1",
            "live": true,
        })
    }

    fn age(path: &Path, age_ms: i64) {
        let when = std::time::SystemTime::now() - std::time::Duration::from_millis(age_ms as u64);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    #[tokio::test]
    async fn a_live_park_is_kept_while_its_record_or_transcript_is_within_the_horizon() {
        let temp = tempfile::tempdir().unwrap();
        let dir = endpoint_dir(temp.path());
        let session = temp.path().join("s.jsonl");
        std::fs::write(&session, "").unwrap();
        let park = write_park(&dir, "a", &live_park(&session.to_string_lossy()));
        let now = chrono::Utc::now().timestamp_millis();
        // The park record is past the horizon but its transcript changed a minute ago: still work.
        age(&park, PARKED_WORK_HORIZON_MS + 60_000);
        assert!(holds_parked_work(&dir, now).await);
        // Both past the horizon: the transcript stays, the automatic pick-up ends.
        age(&session, PARKED_WORK_HORIZON_MS + 60_000);
        assert!(!holds_parked_work(&dir, now).await);
    }

    #[tokio::test]
    async fn a_retired_session_is_not_work() {
        let temp = tempfile::tempdir().unwrap();
        let dir = endpoint_dir(temp.path());
        let session = temp.path().join("s.jsonl");
        std::fs::write(&session, "{\"type\":\"session\",\"id\":\"d1\"}\n").unwrap();
        let session_path = session.to_string_lossy().into_owned();
        write_park(&dir, "a", &live_park(&session_path));
        let now = chrono::Utc::now().timestamp_millis();
        assert!(holds_parked_work(&dir, now).await);
        maho_core::session_retirement::record_retirement(
            temp.path(),
            Some(session_path.as_str()),
            maho_core::session_retirement::RetirementReason::Requested,
        )
        .await
        .unwrap();
        assert!(!holds_parked_work(&dir, now).await);
    }

    #[tokio::test]
    async fn a_live_park_with_a_transcript_keeps_the_endpoint() {
        let temp = tempfile::tempdir().unwrap();
        let dir = endpoint_dir(temp.path());
        let session = temp.path().join("s.jsonl");
        std::fs::write(&session, "").unwrap();
        write_park(&dir, "a", &live_park(&session.to_string_lossy()));
        let now = chrono::Utc::now().timestamp_millis();
        assert!(holds_parked_work(&dir, now).await);
        // A park the host had already put away is not this next host's to reopen.
        std::fs::remove_file(dir.join("handover-parked").join("a.json")).unwrap();
        let mut parked = live_park(&session.to_string_lossy());
        parked["live"] = json!(false);
        write_park(&dir, "a", &parked);
        assert!(!holds_parked_work(&dir, now).await);
    }

    #[tokio::test]
    async fn terminal_or_gone_work_is_not_kept() {
        let temp = tempfile::tempdir().unwrap();
        let dir = endpoint_dir(temp.path());
        let session = temp.path().join("s.jsonl");
        std::fs::write(&session, "").unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        // A session whose task is over is never reopened.
        let mut parked = live_park(&session.to_string_lossy());
        parked["sessionContext"] = json!({"task_status": "completed"});
        let file = write_park(&dir, "a", &parked);
        assert!(!holds_parked_work(&dir, now).await);
        // A park whose transcript is gone has nothing to resume.
        std::fs::remove_file(&file).unwrap();
        write_park(
            &dir,
            "b",
            &live_park(&temp.path().join("missing.jsonl").to_string_lossy()),
        );
        assert!(!holds_parked_work(&dir, now).await);
    }

    #[tokio::test]
    async fn a_record_past_the_horizon_or_unreadable_counts_by_its_age() {
        let temp = tempfile::tempdir().unwrap();
        let dir = endpoint_dir(temp.path());
        // A corrupt record within the horizon counts as work; past it, nothing is kept.
        let file = dir.join("handover-parked").join("c.json");
        std::fs::write(&file, "{not json").unwrap();
        // The age is read from the file itself, so the boundary does not race the wall clock.
        let recorded_at = changed_at(&file).unwrap().unwrap();
        assert!(holds_parked_work(&dir, recorded_at + PARKED_WORK_HORIZON_MS).await);
        assert!(!holds_parked_work(&dir, recorded_at + PARKED_WORK_HORIZON_MS + 1).await);
    }

    #[tokio::test]
    async fn an_absent_or_empty_park_directory_keeps_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let dir = endpoint_dir(temp.path());
        let now = chrono::Utc::now().timestamp_millis();
        assert!(!holds_parked_work(&dir, now).await);
        std::fs::remove_dir(dir.join("handover-parked")).unwrap();
        assert!(!holds_parked_work(&dir, now).await);
    }
}
