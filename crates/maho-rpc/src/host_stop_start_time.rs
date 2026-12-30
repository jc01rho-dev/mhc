//! Start-time evidence for a generation-bound host stop (senpi `host-stop-start-time.ts`).
use std::path::Path;

pub use maho_tool_child::group_ownership::process_start_time_ms;

/// Whether a registration without a start time is expected on this platform. On Windows earlier versions read it
/// through a PowerShell query that could fail while a host started, and recorded `processStartTime: null`; a
/// generation-bound stop cannot compare start times with such a record. New records read the start in process and
/// always carry one.
pub fn process_start_time_is_unreadable() -> bool {
    cfg!(windows)
}

/// The live start time of `pid` now, or `None` when the process is gone or its start time cannot be read.
pub fn read_live_start_time(pid: u32) -> Option<String> {
    crate::host_reservations::read_process_start_time(pid)
}

/// Proves, without a recorded start time, that `pid` is still the process `registration_file`
/// registered: that process started before its generation was first registered (`registered_at`).
/// The file's own times are no cutoff: each write replaces it by rename, so they move with every
/// promotion. A record without the instant (written by an older engine) is not proof.
pub fn started_before_registration(pid: u32, registration_file: &Path) -> bool {
    let Some(started_ms) = read_live_start_time(pid).and_then(|live| process_start_time_ms(&live))
    else {
        return false;
    };
    let registered_at = crate::host_daemon_state::read_file_or_undefined(registration_file)
        .ok()
        .flatten()
        .and_then(|text| crate::host_daemon_state::parse_json(Some(&text)))
        .and_then(|record| record.get("registered_at").and_then(|value| value.as_f64()));
    registered_at.is_some_and(|registered_at| started_ms <= registered_at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn own_process_started_before_a_registration_written_now_but_not_before_an_ancient_one() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("host.pid");
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
            * 1000.;
        fs::write(&file, format!("{{\"registered_at\":{now_ms}}}")).unwrap();
        assert!(started_before_registration(std::process::id(), &file));
        assert!(!started_before_registration(u32::MAX, &file));
        assert!(!started_before_registration(
            std::process::id(),
            &temp.path().join("missing")
        ));
        fs::write(&file, "{\"registered_at\":0}").unwrap();
        assert!(!started_before_registration(std::process::id(), &file));
        fs::write(&file, "{}").unwrap();
        assert!(!started_before_registration(std::process::id(), &file));
    }
    /// 2026-01-01T00:00:00.1234560Z, as a Windows host records it.
    #[cfg(windows)]
    #[test]
    fn a_filetime_is_an_instant_before_a_later_registration() {
        let started = process_start_time_ms("134116992001234560").unwrap();
        // A FILETIME does not fit an f64 exactly; the instant is still good to a fraction of a millisecond.
        assert!((started - 1_767_225_600_123.456).abs() < 0.01, "{started}");
        let registered = 1_767_225_601_000.0;
        assert!(started < registered);
    }
    #[test]
    fn unparseable_start_time_is_not_comparable() {
        assert!(process_start_time_ms("not-a-number").is_none());
    }
}
