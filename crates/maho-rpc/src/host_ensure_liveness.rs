//! What an ensure may conclude about a registered generation that did not answer (senpi
//! `rpc/host-ensure-liveness.ts`): whether anything still accepts at the public path, and whether something
//! stands behind a path no registration names, and whether the generation is alive but stalled (senpi#2566,
//! IS-5). Neither check ever signals anything.
use crate::host_decision::{HostEnsureRefusedError, HostProtocolInfo, HostRefusalReason};
pub use crate::host_ensure::{public_endpoint_accepts, read_host_holder, refuse_if_foreign_held};
use crate::socket_ownership::{
    ListenerVerdict, lsof_socket_holders, socket_entry_listener_state, stat_socket_identity,
};
use std::path::Path;

/// IS-5: a generation nothing can reach whose loop is measurably stalled is still serving its sessions, so it
/// is neither stopped nor stranded beside a new generation: no signal, no successor, registration intact.
pub fn refuse_if_stalled(
    paths: &crate::host_daemon_paths::HostDaemonPaths,
    instance_id: &str,
    socket: &str,
    protocol: Option<&HostProtocolInfo>,
) -> Result<(), HostEnsureRefusedError> {
    let env: std::collections::HashMap<String, String> = maho_support::env_vars().collect();
    let generation = crate::host_daemon_paths::generation_paths(paths, instance_id);
    let stalled = crate::host_stalled_evidence::host_loop_stalled(
        &generation,
        crate::host_stalled_evidence::LoopStallWindow {
            now: crate::host_stalled_evidence::now_ms(),
            error_ms: loop_lag_error_ms(&env) as i64,
            window_ms: crate::host_stalled_evidence::stall_refusal_window_ms(&env) as i64,
        },
    );
    if stalled && crate::host_stalled_evidence::host_child_alive(&generation, |_| {}) != Some(false)
    {
        return Err(HostEnsureRefusedError::new(
            socket,
            HostRefusalReason::HostStalled,
            protocol,
        ));
    }
    Ok(())
}

/// The drift past which a tick is a stall, as the host itself judges it (senpi `loopLagErrorMs`).
fn loop_lag_error_ms(env: &std::collections::HashMap<String, String>) -> f64 {
    crate::host_lifecycle::parse_idle_exit_ms(
        env.get(crate::loop_lag_watchdog::LOOP_LAG_ERROR_MS_ENV)
            .map(String::as_str),
    )
    .unwrap_or(crate::loop_lag_watchdog::DEFAULT_LOOP_LAG_ERROR_MS)
}

fn node_platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

/// Whether something stands behind a public path that no registration names: the gate before an ensure
/// would start a host there. Unlike [`public_endpoint_accepts`] it also counts a listener that refuses only
/// because its backlog is full, because a start there could only lose the bind. An entry this process
/// cannot stat is held.
pub async fn unregistered_endpoint_held(socket: &str) -> bool {
    if cfg!(windows) || socket.starts_with('\0') {
        return false;
    }
    match stat_socket_identity(Path::new(socket)) {
        Ok(None) => false,
        Err(_) => true,
        Ok(Some(_)) => {
            socket_entry_listener_state(socket, node_platform(), lsof_socket_holders)
                .await
                .verdict
                == ListenerVerdict::Live
        }
    }
}

/// Whether an endpoint whose probe accepted nothing (`absent`) may really be gone: only a public entry
/// the start could lose counts (never a named pipe or an abstract socket, and never an entry this process
/// cannot stat), and a live listener whose listen backlog is full fails the connect probe without being
/// gone (oh-my-openagent#15634). Anything else keeps the `foreign_writer` refusal.
pub async fn registered_entry_may_be_absent(socket: &str) -> bool {
    if cfg!(windows) || socket.starts_with('\0') {
        return false;
    }
    // A missing entry (`Ok(None)`) counts too: its listener state is `gone`, so a probe that accepted nothing
    // really means nobody serves this path. A stat this process cannot complete stays refused.
    if stat_socket_identity(Path::new(socket)).is_err() {
        return false;
    }
    socket_entry_listener_state(socket, node_platform(), lsof_socket_holders)
        .await
        .verdict
        != ListenerVerdict::Live
}

const HOLDER_COMMAND_TIMEOUT_MS: u64 = 2_000;
const HOLDER_COMMAND_MAX_CHARS: usize = 200;

/// The `endpoint_occupied` refusal's detail: which process holds the socket, what it runs and for how long, and what
/// to do (oh-my-openagent#14251). Naming the holder never touches it: I1 stands, and ending it stays the user's call.
/// A holder that cannot be named says so and how to find it, so the refusal is never only "something is in the way".
pub async fn describe_unregistered_holder(socket: &str) -> String {
    describe_holders(lsof_socket_holders(socket.to_owned()).await).await
}

async fn describe_holders(pids: Option<Vec<u32>>) -> String {
    let unanswered =
        "no host registration names this socket and its listener did not answer get_protocol_info";
    let pids = pids.unwrap_or_default();
    if pids.is_empty() {
        return format!(
            "{unanswered}; the process holding it could not be named, so find it with `lsof -U` and, if it serves no sessions, end it and ensure again"
        );
    }
    let holders = futures::future::join_all(pids.iter().map(|pid| describe_process(*pid))).await;
    let remedy = pids
        .iter()
        .map(|pid| format!("end pid {pid} (kill {pid})"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{unanswered}; held by {}. If it serves no sessions, {remedy}, then ensure again",
        holders.join("; ")
    )
}

async fn describe_process(pid: u32) -> String {
    let command = read_process_command(pid).await;
    let started_ms = crate::host_reservations::read_process_start_time(pid)
        .and_then(|identity| crate::host_stop_start_time::process_start_time_ms(&identity));
    let what = command.map_or_else(
        || "an unreadable command".to_owned(),
        |command| format!("`{command}`"),
    );
    let age = started_ms.map_or_else(String::new, |started| {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64() * 1000.0);
        format!(", running for {}", format_age(now_ms - started))
    });
    format!("pid {pid} ({what}{age})")
}

async fn read_process_command(pid: u32) -> Option<String> {
    let pid_arg = pid.to_string();
    let output = tokio::time::timeout(
        std::time::Duration::from_millis(HOLDER_COMMAND_TIMEOUT_MS),
        tokio::process::Command::new("ps")
            .args(["-o", "args=", "-p", pid_arg.as_str()])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let command = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if command.is_empty() {
        return None;
    }
    if command.chars().count() > HOLDER_COMMAND_MAX_CHARS {
        let cut: String = command.chars().take(HOLDER_COMMAND_MAX_CHARS).collect();
        return Some(format!("{cut}..."));
    }
    Some(command)
}

/// `45s`, `12m`, `4h 4m`, `1d 7h`: past a day, upstream's `31h 4m` reads in days and hours.
fn format_age(ms: f64) -> String {
    let seconds = (ms / 1000.0).floor().max(0.0) as u64;
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours}h {}m", minutes % 60);
    }
    format!("{}d {}h", hours / 24, hours % 24)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_a_live_listener_holds_an_unregistered_path() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("socket");
        let text = path.to_string_lossy().into_owned();
        assert!(!unregistered_endpoint_held(&text).await);
        let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind");
        assert!(unregistered_endpoint_held(&text).await);
        drop(listener);
        if cfg!(target_os = "linux") {
            assert!(
                !unregistered_endpoint_held(&text).await,
                "a refused entry on linux is dead"
            );
        }
        assert!(!unregistered_endpoint_held("\0abstract").await);
    }

    /// oh-my-openagent#14251: the refusal names the process in the way and what to do about it; a holder that
    /// cannot be named is never invented.
    #[tokio::test]
    async fn an_occupied_endpoint_names_the_process_holding_it_and_the_remedy() {
        let pid = std::process::id();
        let detail = describe_holders(Some(vec![pid])).await;
        assert!(
            detail.contains(&format!("held by pid {pid} (`")),
            "{detail}"
        );
        let binary = std::env::current_exe().expect("test binary");
        let name = binary.file_name().expect("binary name").to_string_lossy();
        assert!(detail.contains(&*name), "{detail}");
        assert!(
            detail.contains(&format!("end pid {pid} (kill {pid})")),
            "{detail}"
        );
        let age = detail
            .split_once("running for ")
            .map(|(_, rest)| rest)
            .expect("an age");
        let digits = age.bytes().take_while(u8::is_ascii_digit).count();
        assert!(
            digits > 0 && matches!(age.as_bytes().get(digits), Some(b's' | b'm' | b'h' | b'd')),
            "{detail}"
        );
        for unknown in [None, Some(Vec::new())] {
            let detail = describe_holders(unknown).await;
            assert!(
                !detail.contains("held by") && !detail.contains("end pid"),
                "{detail}"
            );
        }
    }

    #[test]
    fn an_age_reads_in_its_largest_two_units() {
        assert_eq!(format_age(-5.0), "0s");
        assert_eq!(format_age(45_999.0), "45s");
        assert_eq!(format_age(12.0 * 60_000.0), "12m");
        assert_eq!(format_age((4.0 * 60.0 + 4.0) * 60_000.0), "4h 4m");
        // Upstream's `31h 4m` example, in the days rule: 31 hours is one day and seven hours.
        assert_eq!(format_age((31.0 * 60.0 + 4.0) * 60_000.0), "1d 7h");
        assert_eq!(format_age((51.0 * 60.0) * 60_000.0), "2d 3h");
    }

    #[test]
    fn a_stalled_generation_with_a_live_or_unrecorded_child_is_refused() {
        let temp = tempfile::tempdir().expect("tempdir");
        let paths = crate::host_daemon_paths::host_daemon_directory_paths(temp.path());
        let generation = crate::host_daemon_paths::generation_paths(&paths, "g");
        std::fs::create_dir_all(&generation.dir).expect("generation dir");
        assert!(
            refuse_if_stalled(&paths, "g", "/s", None).is_ok(),
            "no evidence"
        );
        let at = chrono::Utc::now() - chrono::Duration::seconds(1);
        crate::host_stalled_evidence::write_stall_evidence(
            &generation.dir,
            &crate::host_stalled_evidence::HostStallEvidence {
                at: at.to_rfc3339(),
                drift_ms: 9_000.,
                process_cpu_ms: 0.,
                heap_delta_mb: 0.,
                session_id: None,
                tool: None,
            },
        )
        .expect("evidence");
        let refused = refuse_if_stalled(&paths, "g", "/s", None).expect_err("stalled");
        assert_eq!(refused.reason, HostRefusalReason::HostStalled);
        let mut dead = std::process::Command::new("true").spawn().expect("spawn");
        let pid = dead.id();
        dead.wait().expect("wait");
        std::fs::write(
            &generation.child_pid_file,
            serde_json::json!({"pid": pid}).to_string(),
        )
        .expect("child pid");
        assert!(
            refuse_if_stalled(&paths, "g", "/s", None).is_ok(),
            "a dead child is not a stalled host"
        );
    }
}
