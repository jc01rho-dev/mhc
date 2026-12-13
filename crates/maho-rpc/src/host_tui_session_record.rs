//! The session a `tui` endpoint holds, on disk (senpi `host-tui-session-record.ts`): the one record that survives
//! an unclean terminal exit (senpi#2680). Registration writes it into the endpoint directory next to
//! `endpoint.json`, under the same ensure lock as the generation record; a clean exit removes it with the
//! directory, and `host gc` removes it the same way. `host status --all` reads it only as a FALLBACK - a terminal
//! that answers names its session through `list_sessions` - and only when the record's `pid` and
//! `processStartTime` match the endpoint's current generation, so a terminal reusing a socket path never inherits
//! the session the previous one held.
use crate::host_daemon_paths::HostDaemonPaths;
use crate::host_daemon_state::{parse_json, read_file_or_undefined};
use serde_json::{Value, json};

/// The session a terminal's registration names: exactly what its live `list_sessions` row says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TuiEndpointSession {
    pub id: String,
    pub path: Option<String>,
    pub name: Option<String>,
    pub cwd: Option<String>,
}

/// The recorded session, stamped with the generation that wrote it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TuiSessionRecord {
    pub session: TuiEndpointSession,
    pub pid: u32,
    pub process_start_time: Option<String>,
}

/// Writes the record whole (`write_state_file` stages it and renames it into place), so a reader never sees it torn.
pub fn write_tui_session_record(
    paths: &HostDaemonPaths,
    session: &TuiEndpointSession,
    pid: u32,
    process_start_time: Option<&str>,
) -> Result<(), crate::host_daemon_paths::HostDaemonStateError> {
    crate::host_daemon_state::write_state_file(
        &paths.tui_session_file,
        &json!({
            "id": session.id,
            "path": session.path,
            "name": session.name,
            "cwd": session.cwd,
            "pid": pid,
            "processStartTime": process_start_time,
        }),
    )
}

/// The recorded session, or nothing when the directory holds none a reader may trust.
pub fn read_tui_session_record(paths: &HostDaemonPaths) -> Option<TuiSessionRecord> {
    let text = read_file_or_undefined(&paths.tui_session_file).ok()??;
    let parsed = parse_json(Some(&text))?;
    let id = parsed
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;
    let pid = parsed
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())?;
    let text = |key: &str| parsed.get(key).and_then(Value::as_str).map(str::to_owned);
    Some(TuiSessionRecord {
        session: TuiEndpointSession {
            id: id.to_owned(),
            path: text("path"),
            name: text("name"),
            cwd: text("cwd"),
        },
        pid,
        process_start_time: text("processStartTime"),
    })
}

/// The record names this generation exactly when its pid AND processStartTime match it.
pub fn tui_session_record_matches(
    record: &TuiSessionRecord,
    pid: u32,
    process_start_time: Option<&str>,
) -> bool {
    record.pid == pid && record.process_start_time.as_deref() == process_start_time
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_round_trips_and_a_nameless_or_pidless_one_is_untrusted() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths(
            &temp.path().join("t.sock").to_string_lossy(),
            temp.path(),
        );
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        assert_eq!(read_tui_session_record(&paths), None);
        let session = TuiEndpointSession {
            id: "s-1".into(),
            path: Some("/s.jsonl".into()),
            name: None,
            cwd: Some("/w".into()),
        };
        write_tui_session_record(&paths, &session, 7, Some("start")).unwrap();
        let record = read_tui_session_record(&paths).unwrap();
        assert_eq!(record.session, session);
        assert!(tui_session_record_matches(&record, 7, Some("start")));
        assert!(!tui_session_record_matches(&record, 8, Some("start")));
        assert!(!tui_session_record_matches(&record, 7, Some("other")));
        for broken in [r#"{"id":"","pid":7}"#, r#"{"id":"s"}"#, "{"] {
            std::fs::write(&paths.tui_session_file, broken).unwrap();
            assert_eq!(read_tui_session_record(&paths), None, "{broken}");
        }
    }
}
