use std::path::Path;

use serde_json::Value;

/// senpi's session-holder records (senpi core/session-holders.ts): a process that has a session file
/// open publishes <sessions>/<project>/session-holders/<encodeURIComponent sessionId>/<pid>.json. A
/// host session's record names its host endpoint (host_instance/host_socket); a standalone terminal's
/// names neither. (The upstream start.claim of a starting process is not ported: the fork writes its
/// holder record synchronously at open and holds no claim file.)
///
/// Port of omo thread/wake/session-holder.ts (omo#17475, 2996ae53a2): whether this process is the
/// session's standalone holder, so the carrier leaves the wake to the session's own control-endpoint
/// drain instead of opening a host for a session the engine refuses as held.
/// The record's start time is floored to the second; leave room for the clock difference against the
/// process start read now.
const STARTED_AT_TOLERANCE_MS: f64 = 3_000.0;

fn holder_record(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    let parsed: Value = serde_json::from_str(&text).ok()?;
    parsed.is_object().then_some(parsed)
}

fn is_holder_record(name: &str) -> bool {
    name.strip_suffix(".json")
        .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit()))
}

/// This process's start instant in epoch milliseconds, as a holder record stores it.
fn own_started_at_ms() -> Option<u64> {
    match maho_support::process_probe::probe(std::process::id()) {
        maho_support::process_probe::ProcessProbe::Alive { started_ms, .. } => started_ms,
        _ => None,
    }
}

/// Upstream heldByThisStandaloneProcess: whether senpi's own holder records prove this process holds
/// session_path as a standalone terminal: its <pid>.json record names this pid, this cwd and this
/// process's start time, carries no host endpoint, and no other holder record stands beside it.
/// Anything missing, unreadable or contradictory answers false, so the caller keeps the normal wake
/// and recovery.
pub fn held_by_this_standalone_process(durable_id: &str, session_path: &str, cwd: &str) -> bool {
    let Some(started_at) = own_started_at_ms() else {
        return false;
    };
    let Some(parent) = Path::new(session_path).parent() else {
        return false;
    };
    let directory =
        parent
            .join("session-holders")
            .join(maho_core::schedule::runner_lease::encode_session_id(
                durable_id,
            ));
    let Ok(entries) = std::fs::read_dir(&directory) else {
        return false;
    };
    let pid = std::process::id();
    let own_record = format!("{pid}.json");
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let name: &str = name.as_ref();
        if is_holder_record(name) && name != own_record.as_str() {
            return false;
        }
    }
    let Some(record) = holder_record(&directory.join(&own_record)) else {
        return false;
    };
    record.get("pid").and_then(Value::as_u64) == Some(u64::from(pid))
        && record.get("cwd").and_then(Value::as_str) == Some(cwd)
        && record.get("host_instance").is_none()
        && record.get("host_socket").is_none()
        && record
            .get("processStartedAtMs")
            .and_then(Value::as_f64)
            .is_some_and(|started| (started - started_at as f64).abs() <= STARTED_AT_TOLERANCE_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_holder(dir: &Path, durable_id: &str, name: &str, record: Value) -> std::path::PathBuf {
        let holders = dir.join("session-holders").join(durable_id);
        std::fs::create_dir_all(&holders).expect("holder directory");
        let path = holders.join(name);
        std::fs::write(&path, record.to_string()).expect("holder record");
        path
    }

    fn own_record(sessions: &Path, durable_id: &str) -> std::path::PathBuf {
        let started_at = own_started_at_ms().expect("this process's start");
        write_holder(
            sessions,
            durable_id,
            &format!("{}.json", std::process::id()),
            serde_json::json!({
                "pid": std::process::id(),
                "processStartedAtMs": started_at,
                "cwd": "/work/project",
            }),
        )
    }

    #[test]
    fn this_process_is_the_standalone_holder_of_its_own_record() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let sessions = tmp.path().join("sessions");
        own_record(&sessions, "s1");
        assert!(held_by_this_standalone_process(
            "s1",
            &sessions.join("s1.jsonl").to_string_lossy(),
            "/work/project"
        ));
    }

    #[test]
    fn a_missing_record_leaves_the_wake_to_the_normal_path() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let session = tmp.path().join("s1.jsonl");
        assert!(!held_by_this_standalone_process(
            "s1",
            &session.to_string_lossy(),
            "/work/project"
        ));
    }

    #[test]
    fn another_holders_record_beside_this_one_refuses_the_standalone_claim() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let sessions = tmp.path().join("sessions");
        own_record(&sessions, "s1");
        write_holder(
            &sessions,
            "s1",
            "999999.json",
            serde_json::json!({"pid": 999999, "cwd": "/work/project"}),
        );
        assert!(!held_by_this_standalone_process(
            "s1",
            &sessions.join("s1.jsonl").to_string_lossy(),
            "/work/project"
        ));
    }

    #[test]
    fn a_host_record_is_not_a_standalone_holder() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let sessions = tmp.path().join("sessions");
        let started_at = own_started_at_ms().expect("this process's start");
        write_holder(
            &sessions,
            "s1",
            &format!("{}.json", std::process::id()),
            serde_json::json!({
                "pid": std::process::id(),
                "processStartedAtMs": started_at,
                "cwd": "/work/project",
                "host_instance": "generation-1",
            }),
        );
        assert!(!held_by_this_standalone_process(
            "s1",
            &sessions.join("s1.jsonl").to_string_lossy(),
            "/work/project"
        ));
    }

    #[test]
    fn a_record_of_another_cwd_or_start_is_refused() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let sessions = tmp.path().join("sessions");
        own_record(&sessions, "s1");
        let session = sessions.join("s1.jsonl");
        assert!(!held_by_this_standalone_process(
            "s1",
            &session.to_string_lossy(),
            "/work/elsewhere"
        ));
        write_holder(
            &sessions,
            "s2",
            &format!("{}.json", std::process::id()),
            serde_json::json!({
                "pid": std::process::id(),
                "processStartedAtMs": own_started_at_ms().unwrap_or(0) + 60_000,
                "cwd": "/work/project",
            }),
        );
        assert!(!held_by_this_standalone_process(
            "s2",
            &session.to_string_lossy(),
            "/work/project"
        ));
    }
}
