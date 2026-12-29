//! A host from before layout 2: the process a FLAT `<agentDir>/rpc-host-daemon/host.pid` names (senpi
//! `rpc/host-legacy.ts`). This build never writes and never removes that file. Two acts are allowed on its
//! strength, both only while the record's identity guard (pid plus start time) still matches the live
//! process: a DRAIN of a host that says it can be drained, and an ensure's takeover of such a
//! host when it reports no session at all.
//!
//! A host that GRANTS its own handoffs (`handoff_admission`, senpi#7044) ignores SIGUSR1, so the flat record
//! licenses asking it instead: the ensure requests the grant a handoff would, for this build's engine, and
//! presents it back. Such a host refuses a build older than itself, and then the ensure refuses `legacy_host`.
//!
//! An unstamped record belongs to the agent directory's default socket, the only endpoint those writers
//! kept in the flat directory.
use crate::host_daemon_paths::HostDaemonPaths;
use crate::host_daemon_state::{parse_json, read_file_or_undefined};
use crate::host_decision::{HandoffSupport, handoff_support};
use crate::host_handoff_admission_request::{
    AdmittedDrainOutcome, HandoffAdmissionOutcome, HandoffAdmissionTerms,
};
use crate::host_probe::{probe_protocol_info, probe_session_count};
use crate::host_reservations::process_is_live;
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyHostRecord {
    pub pid: u32,
    pub process_start_time: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyHost {
    pub record: LegacyHostRecord,
    pub socket: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LegacyHostVerdict {
    Absent,
    Idle(LegacyHost, HandoffSupport),
    Held(String),
}

const LEGACY_PROBE_TIMEOUT_MS: u64 = 10_000;
pub const DEFAULT_LEGACY_DRAIN_TIMEOUT_MS: u64 = LEGACY_PROBE_TIMEOUT_MS;

/// An ensure's whole dealing with a legacy host: nothing to do, or drain an idle one and wait until it is
/// gone. Returns the refusal detail when the ensure must refuse `legacy_host` instead. `probe(pid)` reads a
/// live process's start time (production: `read_process_start_time`).
pub async fn retire_idle_legacy_host<P>(
    paths: &HostDaemonPaths,
    probe: P,
    drain_timeout_ms: u64,
) -> std::io::Result<Option<String>>
where
    P: Fn(u32) -> Option<String>,
{
    let (host, support) = match judge_legacy_host(paths, &probe).await? {
        LegacyHostVerdict::Absent => return Ok(None),
        LegacyHostVerdict::Held(detail) => return Ok(Some(detail)),
        LegacyHostVerdict::Idle(host, support) => (host, support),
    };
    if let Some(refused) = ask_to_drain(&host, support).await? {
        return Ok(Some(refused));
    }
    if wait_until_gone(&host.record, &probe, drain_timeout_ms).await? {
        return Ok(None);
    }
    Ok(Some(format!(
        "pid {} ({}) was asked to drain and is still running after {drain_timeout_ms}ms; retry once it exits",
        host.record.pid, host.socket
    )))
}

pub fn read_legacy_host(paths: &HostDaemonPaths) -> std::io::Result<Option<LegacyHost>> {
    let Some(record) = parse_json(read_file_or_undefined(&paths.legacy_pid_file)?.as_deref())
    else {
        return Ok(None);
    };
    let Some(pid) = record
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 0)
    else {
        return Ok(None);
    };
    let socket = record
        .get("socket")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let agent_dir = paths.flat_dir.parent().unwrap_or(&paths.flat_dir);
            agent_dir
                .join("rpc")
                .join("rpc.sock")
                .to_string_lossy()
                .into_owned()
        });
    Ok(Some(LegacyHost {
        record: LegacyHostRecord {
            pid,
            process_start_time: record
                .get("processStartTime")
                .and_then(Value::as_str)
                .map(str::to_owned),
        },
        socket,
    }))
}

/// How the record's identity guard stands: `None` is a live pid whose start time cannot be read.
fn record_matches(
    record: &LegacyHostRecord,
    probe: &impl Fn(u32) -> Option<String>,
) -> Option<bool> {
    if !process_is_live(record.pid) {
        return Some(false);
    }
    let live = probe(record.pid)?;
    Some(
        record
            .process_start_time
            .as_deref()
            .is_none_or(|recorded| recorded == live),
    )
}

/// Whether an ensure may retire the legacy host: `Idle` only when the process is proven, its endpoint
/// answers with the drain capability, and the host lists no session. Nothing unproven is ever signalled.
async fn judge_legacy_host(
    paths: &HostDaemonPaths,
    probe: &impl Fn(u32) -> Option<String>,
) -> std::io::Result<LegacyHostVerdict> {
    let Some(host) = read_legacy_host(paths)? else {
        return Ok(LegacyHostVerdict::Absent);
    };
    let pid = host.record.pid;
    let place = format!("pid {pid} ({})", host.socket);
    match record_matches(&host.record, probe) {
        Some(false) => return Ok(LegacyHostVerdict::Absent),
        None => {
            crate::host_supervisor_log::log_unknown_host_identity("legacy_host.pid", pid);
            return Ok(LegacyHostVerdict::Held(format!(
                "{place} cannot be proven to be the process its record names; stop it by hand"
            )));
        }
        Some(true) => {}
    }
    if cfg!(windows) {
        return Ok(LegacyHostVerdict::Held(format!(
            "{place} cannot be drained on win32; it exits once idle, then retry"
        )));
    }
    let protocol = probe_protocol_info(&host.socket, LEGACY_PROBE_TIMEOUT_MS).await;
    let support = protocol
        .as_ref()
        .and_then(|protocol| handoff_support(&protocol.capabilities));
    let Some(support) = support else {
        let why = if protocol.is_some() {
            "cannot drain"
        } else {
            "does not answer"
        };
        return Ok(LegacyHostVerdict::Held(format!(
            "{place} {why}; it is never signalled - stop it by hand, then retry"
        )));
    };
    let sessions = probe_session_count(&host.socket, LEGACY_PROBE_TIMEOUT_MS).await;
    if sessions == Some(0) {
        return Ok(LegacyHostVerdict::Idle(host, support));
    }
    Ok(LegacyHostVerdict::Held(busy_legacy_host_detail(
        pid,
        &host.socket,
        sessions,
    )))
}

/// Why a proven legacy host that holds work is left alone, and the command that retires it.
pub fn busy_legacy_host_detail(pid: u32, socket: &str, sessions: Option<usize>) -> String {
    format!(
        "pid {pid} ({socket}) holds {}; run `{} host stop --drain --socket {socket}` to let it finish that work and exit, then retry",
        describe_sessions(sessions),
        maho_core::config::app_command()
    )
}

pub fn describe_sessions(sessions: Option<usize>) -> String {
    match sessions {
        None => "an unknown number of sessions".into(),
        Some(count) => format!("{count} open session{}", if count == 1 { "" } else { "s" }),
    }
}

#[cfg(unix)]
fn send_drain(pid: u32) -> std::io::Result<()> {
    // A host that exits before the signal lands has already done what was asked (ESRCH).
    crate::host_stop::signal_generation(pid, rustix::process::Signal::USR1)
        .map(|_| ())
        .map_err(std::io::Error::from)
}
#[cfg(not(unix))]
fn send_drain(_pid: u32) -> std::io::Result<()> {
    Err(std::io::Error::other(
        "a legacy host cannot be drained on this platform",
    ))
}

/// Asks the idle host to drain, the way it can be asked: SIGUSR1 for a host from before the grant (one that exits
/// before the signal lands has already done what was asked, ESRCH), the grant it issues presented back for a host
/// that grants its own handoffs. Returns why the host will not be drained, when it refuses this build.
async fn ask_to_drain(
    host: &LegacyHost,
    support: HandoffSupport,
) -> std::io::Result<Option<String>> {
    if support == HandoffSupport::Legacy {
        send_drain(host.record.pid)?;
        return Ok(None);
    }
    let outcome = crate::host_handoff_admission_request::request_handoff_admission(
        &host.socket,
        HandoffAdmissionTerms {
            successor_engine: Some(maho_core::engine_build_identity::engine_build_identity()),
            downgrade_consent: None,
        },
        LEGACY_PROBE_TIMEOUT_MS,
    )
    .await;
    let mut admission = match outcome {
        HandoffAdmissionOutcome::Admitted { admission } => admission,
        HandoffAdmissionOutcome::Refused { detail, .. } => {
            return Ok(Some(format!(
                "pid {} ({}) does not admit being replaced by this build ({detail}); it keeps serving",
                host.record.pid, host.socket
            )));
        }
    };
    if admission.drain(LEGACY_PROBE_TIMEOUT_MS).await == AdmittedDrainOutcome::Unconfirmed {
        return Ok(Some(format!(
            "pid {} ({}) did not confirm the drain; it keeps serving",
            host.record.pid, host.socket
        )));
    }
    admission.close();
    Ok(None)
}

/// Waits for the proven process to leave. While waiting, an unreadable identity is NOT gone.
async fn wait_until_gone(
    record: &LegacyHostRecord,
    probe: &impl Fn(u32) -> Option<String>,
    timeout_ms: u64,
) -> std::io::Result<bool> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    // An unreadable identity is NOT gone, so only `Some(false)` (the probe proved the process is
    // not this record) ends the wait; the shared helper polls once more at the deadline.
    Ok(
        crate::deadline::wait_until(deadline, crate::deadline::POLL_INTERVAL, || {
            record_matches(record, probe) == Some(false)
        })
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(dir: &std::path::Path) -> HostDaemonPaths {
        crate::host_daemon_paths::create_host_daemon_paths(
            &dir.join("rpc/rpc.sock").to_string_lossy(),
            dir,
        )
    }

    #[test]
    fn records_are_read_with_the_default_socket_when_unstamped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = paths(dir.path());
        assert_eq!(read_legacy_host(&paths).expect("read"), None);
        std::fs::create_dir_all(&paths.flat_dir).expect("mkdir");
        std::fs::write(
            &paths.legacy_pid_file,
            r#"{"pid":42,"processStartTime":"7"}"#,
        )
        .expect("write");
        let host = read_legacy_host(&paths).expect("read").expect("host");
        assert_eq!(
            host.record,
            LegacyHostRecord {
                pid: 42,
                process_start_time: Some("7".into())
            }
        );
        assert_eq!(
            host.socket,
            dir.path().join("rpc").join("rpc.sock").to_string_lossy()
        );
        std::fs::write(&paths.legacy_pid_file, r#"{"pid":42,"socket":"/s"}"#).expect("write");
        assert_eq!(
            read_legacy_host(&paths)
                .expect("read")
                .expect("host")
                .socket,
            "/s"
        );
    }

    #[tokio::test]
    async fn a_dead_or_recycled_record_is_absent_and_an_unreadable_one_is_held() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = paths(dir.path());
        std::fs::create_dir_all(&paths.flat_dir).expect("mkdir");
        let me = std::process::id();
        std::fs::write(
            &paths.legacy_pid_file,
            format!(r#"{{"pid":{me},"processStartTime":"1"}}"#),
        )
        .expect("write");
        assert_eq!(
            judge_legacy_host(&paths, &|_| Some("2".into()))
                .await
                .expect("judge"),
            LegacyHostVerdict::Absent
        );
        assert!(matches!(
            judge_legacy_host(&paths, &|_| None).await.expect("judge"),
            LegacyHostVerdict::Held(detail) if detail.ends_with("cannot be proven to be the process its record names; stop it by hand")
        ));
        assert_eq!(
            retire_idle_legacy_host(&paths, |_| Some("2".into()), 10)
                .await
                .expect("retire"),
            None
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_drained_host_that_stays_is_reported() {
        let record = LegacyHostRecord {
            pid: std::process::id(),
            process_start_time: Some("1".into()),
        };
        let still = wait_until_gone(&record, &|_| Some("1".into()), 200)
            .await
            .expect("wait");
        assert!(!still);
        let gone = wait_until_gone(&record, &|_| Some("other".into()), 200)
            .await
            .expect("wait");
        assert!(gone);
    }

    #[test]
    fn session_counts_are_described() {
        assert_eq!(describe_sessions(None), "an unknown number of sessions");
        assert_eq!(describe_sessions(Some(1)), "1 open session");
        assert_eq!(describe_sessions(Some(3)), "3 open sessions");
        let detail = busy_legacy_host_detail(5, "/s", Some(2));
        assert!(detail.contains("host stop --drain --socket /s"), "{detail}");
        // The hint names the executable, not the display name (senpi/mhc #741).
        assert!(
            detail.contains(&format!(
                "`{} host stop --drain --socket /s`",
                maho_core::config::app_command()
            )),
            "{detail}"
        );
    }
}
