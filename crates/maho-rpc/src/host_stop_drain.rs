//! `drain_host`: asking a generation to finish its work and leave (senpi `host-stop-drain.ts`, senpi#3653).
//!
//! A drain ends no work, so it is permitted against any generation whose record PROVES the process
//! serving this endpoint (pid + start time) - the current one by default, or one NAMED by instance id.
//!
//! Two channels exist, chosen on evidence, never on platform:
//! - the drain REQUEST file, used whenever the generation advertises it reads one AND that advertisement
//!   names the very pid just proven. It needs no signal, so it is the only channel a win32 generation has;
//! - SIGUSR1, kept for a generation from before the request existed, and only where the signal drains: POSIX, a
//!   host advertising the legacy `generation_handoff`, and the generation that host actually is. A named generation
//!   the endpoint does not answer as is never signalled, and neither is a host that grants its own handoffs
//!   (senpi#7044): it ignores a bare SIGUSR1 and is asked through its request.
//!
//! Anything else is refused (`drain_unsupported`). `wait_ms` turns the request into "drained and gone": the
//! answer then says whether the process exited within the bound, judged only on positive evidence (the pid
//! is gone, or now names a different process); an identity that cannot be read is not an exit.
//!
//! A CONDITIONAL drain (`if_idle`, senpi#6819) has no signal or file fallback: only the host itself can decide,
//! atomically, that it is idle, so it is asked over the socket and an unanswered or older host refuses
//! `drain_unsupported` - an idle verdict that could not be proven is never taken as idle.
//!
//! The answer waits, briefly, until the generation holds its open sessions (`drain-held.json`, senpi#9537): only a run
//! cut after that is a planned cut, so a caller that ends the host next must not outrun the holds.
pub use crate::host_stop_intent::read_drain_watch;
use crate::host_stop_intent::read_drain_watch_record;
use crate::{
    host_daemon_paths::{HostDaemonPaths, generation_paths},
    host_daemon_registration::RegisteredHost,
    host_daemon_state::{parse_json, read_file_or_undefined},
    host_reservations::{process_is_live, read_process_start_time},
};
use serde_json::Value;
use std::{io, path::Path, time::Duration};
/// How often a `wait_ms` drain re-checks whether the generation's process has gone.
pub const EXIT_POLL_MS: u64 = 100;
/// A healthy host holds its sessions within milliseconds of the request; a stalled one must not
/// stall its asker (senpi#9528/#9537).
pub const HELD_WAIT_MS: u64 = 1_500;
const HELD_POLL_MS: u64 = 10;
pub const DEFAULT_DRAIN_PROBE_TIMEOUT_MS: u64 = 10_000;
pub struct DrainHostOptions {
    pub socket: String,
    /// Drain this generation instead of the one the pointer names.
    pub instance_id: Option<String>,
    /// Wait up to this long for the drained generation to exit, and report whether it did.
    pub wait_ms: Option<u64>,
    /// With a named drain: the host refuses a busy or attached generation instead of draining it (senpi#6819).
    pub if_idle: bool,
    pub timeout_ms: Option<u64>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrainHostResult {
    Drained {
        pid: u32,
        instance_id: Option<String>,
        /// Present when the caller waited: whether the generation's process exited within `wait_ms`.
        exited: Option<bool>,
    },
    Refuse {
        reason: &'static str,
    },
}
/// `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$` and no `..` (senpi `isGenerationId`).
pub fn is_generation_id(instance_id: &str) -> bool {
    let bytes = instance_id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        && !instance_id.contains("..")
}
/// One NAMED generation's record, whatever the pointer says. The record proves nothing by itself.
pub fn read_generation_registration(
    paths: &HostDaemonPaths,
    instance_id: &str,
) -> io::Result<Option<RegisteredHost>> {
    let text = read_file_or_undefined(&generation_paths(paths, instance_id).pid_file)?;
    let Some(record) = parse_json(text.as_deref()) else {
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
    let process_start_time = match record.get("processStartTime") {
        Some(Value::Null) => None,
        Some(Value::String(value)) if !value.trim().is_empty() => Some(value.clone()),
        _ => return Ok(None),
    };
    let writer=record.get("writer").filter(|writer|writer.is_object()&&writer["pid"].is_number()).map(|writer|serde_json::json!({"pid":writer["pid"],"startTime":writer["startTime"].as_str()}));
    Ok(Some(RegisteredHost {
        pid,
        process_start_time,
        socket: record
            .get("socket")
            .and_then(Value::as_str)
            .map(str::to_owned),
        instance_id: instance_id.into(),
        generation: record
            .get("generation")
            .and_then(Value::as_f64)
            .unwrap_or(0.),
        writer,
    }))
}
/// The pid a legacy (pre-generation) record proves for this endpoint, when its start time still matches.
pub fn proven_legacy_owner(paths: &HostDaemonPaths, socket: &str) -> Option<u32> {
    proven_legacy_identity(paths, socket).map(|(pid, _)| pid)
}

fn proven_legacy_identity(paths: &HostDaemonPaths, socket: &str) -> Option<(u32, String)> {
    let record = crate::host_daemon_registration::read_legacy_host_record(paths)?;
    let pid = record
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 0)?;
    let recorded = record.get("processStartTime").and_then(Value::as_str)?;
    let same_endpoint = record
        .get("socket")
        .and_then(Value::as_str)
        .is_some_and(|recorded| {
            crate::host_ensure::normalize_socket_path(recorded)
                == crate::host_ensure::normalize_socket_path(socket)
        });
    (same_endpoint && read_process_start_time(pid).as_deref() == Some(recorded))
        .then(|| (pid, recorded.to_owned()))
}
/// Records a drain request for whoever polls `file`. Atomic: a reader sees no request or a whole one.
pub fn write_drain_request(
    file: &Path,
    sender_pid: u32,
    sender_kind: &str,
    reason: &str,
) -> io::Result<()> {
    crate::host_stop_intent::write_drain_request(
        file,
        &crate::host_stop_intent::HostStopSender {
            pid: sender_pid,
            kind: sender_kind.into(),
            generation: None,
        },
        reason,
    )
}
pub async fn drain_host(
    paths: &HostDaemonPaths,
    options: DrainHostOptions,
) -> io::Result<DrainHostResult> {
    let named = options.instance_id.as_deref();
    if named.is_some_and(|named| !is_generation_id(named)) {
        return Ok(DrainHostResult::Refuse {
            reason: "unknown_owner",
        });
    }
    let registered = match named {
        None => crate::host_daemon_registration::read_host_registration(paths)?,
        Some(named) => read_generation_registration(paths, named)?,
    };
    let owner = crate::host_daemon_registration::proven_owner(registered.as_ref(), &options.socket);
    if options.if_idle {
        return conditional_drain(owner, options).await;
    }
    if let Some(owner) = owner
        && ask_through_request(paths, &owner.instance_id, owner.pid).await?
    {
        return Ok(drained(
            owner.pid,
            owner.process_start_time.as_deref(),
            Some(&owner.instance_id),
            options.wait_ms,
        )
        .await);
    }
    if named.is_some() && owner.is_none() {
        return Ok(DrainHostResult::Refuse {
            reason: "unknown_owner",
        });
    }
    let legacy = if owner.is_none() {
        proven_legacy_identity(paths, &options.socket)
    } else {
        None
    };
    let pid = owner
        .map(|owner| owner.pid)
        .or_else(|| legacy.as_ref().map(|(pid, _)| *pid));
    let Some(pid) = pid else {
        return Ok(DrainHostResult::Refuse {
            reason: "unknown_owner",
        });
    };
    // A host that answered but could not be proven is never signalled (senpi#7568).
    let host = match crate::host_probe::probe_protocol_info_or_refusal(
        &options.socket,
        options.timeout_ms.unwrap_or(DEFAULT_DRAIN_PROBE_TIMEOUT_MS),
    )
    .await
    {
        Ok(host) => host,
        Err(refusal) => {
            return Ok(DrainHostResult::Refuse {
                reason: refusal.code,
            });
        }
    };
    // A generation only a flat record proves has no registration to name it: the endpoint's own answer does.
    let answering = host.as_ref().and_then(|host| host.instance_id.clone());
    if owner.is_none()
        && let Some(answering) = &answering
        && is_generation_id(answering)
        && ask_through_request(paths, answering, pid).await?
    {
        return Ok(drained(pid, None, None, options.wait_ms).await);
    }
    // SIGUSR1 terminates a process that installed no handler for it, and a host that grants its own handoffs ignores
    // it: only a POSIX host that advertises the legacy drain, and that is the generation being asked, is signalled.
    // The generation asked is the named one, else the pointer's proven owner: a socket answering as another
    // generation is never signalled (senpi `answersAsTarget`).
    let target_id = owner.map(|owner| owner.instance_id.as_str()).or(named);
    let answers_as_target = target_id.is_none() || answering.as_deref() == target_id;
    let capable = host.as_ref().is_some_and(|host| {
        crate::host_decision::handoff_support(&host.capabilities)
            == Some(crate::host_decision::HandoffSupport::Legacy)
    });
    if !capable || !answers_as_target || cfg!(windows) {
        return Ok(DrainHostResult::Refuse {
            reason: "drain_unsupported",
        });
    }
    let still_proven = match owner {
        Some(owner) => {
            crate::host_daemon_registration::proven_owner(Some(owner), &options.socket).is_some()
        }
        None => legacy.is_some_and(|(_, start)| {
            read_process_start_time(pid).as_deref() == Some(start.as_str())
        }),
    };
    if !still_proven {
        return Ok(DrainHostResult::Refuse {
            reason: "unknown_owner",
        });
    }
    signal_drain(pid)?;
    Ok(match owner {
        Some(owner) => {
            drained(
                pid,
                owner.process_start_time.as_deref(),
                Some(&owner.instance_id),
                options.wait_ms,
            )
            .await
        }
        None => drained(pid, None, None, options.wait_ms).await,
    })
}
/// Writes the drain request of the generation `instance_id` when its watch names the proven `pid`; false otherwise.
async fn ask_through_request(
    paths: &HostDaemonPaths,
    instance_id: &str,
    pid: u32,
) -> io::Result<bool> {
    let generation = generation_paths(paths, instance_id);
    let Some((watched_pid, reports_held)) = read_drain_watch_record(&generation.drain_watch_file)
    else {
        return Ok(false);
    };
    if watched_pid != pid {
        return Ok(false);
    }
    match write_drain_request(
        &generation.drain_request_file,
        std::process::id(),
        "stop",
        "operator_drain",
    ) {
        Ok(()) => {}
        // The generation ended and released its directory between the ownership check and this write: it is
        // already drained, and the caller's exit check reports it.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if reports_held {
        wait_for_held(&generation.drain_held_file, pid).await;
    }
    Ok(true)
}
/// Until the generation reported its holds, or left: a generation that is gone parked every
/// session itself (senpi#9528/#9537).
async fn wait_for_held(file: &Path, pid: u32) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(HELD_WAIT_MS);
    while !drain_held_reported(file) && process_is_live(pid) {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        tokio::time::sleep_until(deadline.min(now + Duration::from_millis(HELD_POLL_MS))).await;
    }
}
/// Whether the generation's `drain-held.json` names a JSON object: any marker means the drain
/// reported its holds.
fn drain_held_reported(file: &Path) -> bool {
    parse_json(std::fs::read_to_string(file).ok().as_deref()).is_some()
}
/// The conditional drain's socket ask (senpi#6819): no file or signal fallback - a host that does not answer, or
/// answers anything but `drained`/a named refusal, cannot prove it was idle and refuses `drain_unsupported`.
async fn conditional_drain(
    owner: Option<&RegisteredHost>,
    options: DrainHostOptions,
) -> io::Result<DrainHostResult> {
    use crate::host_conditional_drain::ConditionalDrainRefusal as Refusal;
    let Some(owner) = owner else {
        return Ok(DrainHostResult::Refuse {
            reason: Refusal::UnknownOwner.as_str(),
        });
    };
    let command = crate::host_conditional_drain::conditional_drain_command(
        "drain-if-idle",
        &owner.instance_id,
    );
    let reply = crate::host_probe::request_on_socket(
        &options.socket,
        &command,
        options.timeout_ms.unwrap_or(DEFAULT_DRAIN_PROBE_TIMEOUT_MS),
    )
    .await;
    // `request_on_socket` answers the successful reply's `data` itself, so the decision is read from `reply` directly.
    let Some(reply_reason) = reply
        .as_ref()
        .and_then(crate::host_conditional_drain::conditional_drain_decision)
    else {
        let host_drained = reply
            .as_ref()
            .is_some_and(|data| data["action"] == "drained");
        if !host_drained {
            return Ok(DrainHostResult::Refuse {
                reason: Refusal::DrainUnsupported.as_str(),
            });
        }
        return Ok(drained(
            owner.pid,
            owner.process_start_time.as_deref(),
            Some(&owner.instance_id),
            options.wait_ms,
        )
        .await);
    };
    Ok(DrainHostResult::Refuse {
        reason: reply_reason.as_str(),
    })
}
async fn drained(
    pid: u32,
    start_time: Option<&str>,
    instance_id: Option<&str>,
    wait_ms: Option<u64>,
) -> DrainHostResult {
    let exited = match wait_ms {
        None => None,
        Some(wait_ms) => Some(wait_for_exit(pid, start_time, wait_ms).await),
    };
    DrainHostResult::Drained {
        pid,
        instance_id: instance_id.map(str::to_owned),
        exited,
    }
}
async fn wait_for_exit(pid: u32, start_time: Option<&str>, wait_ms: u64) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
    loop {
        if exited_now(pid, start_time, process_is_live, read_process_start_time) {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        tokio::time::sleep_until(deadline.min(now + Duration::from_millis(EXIT_POLL_MS))).await;
    }
}
/// Exit judged only on positive evidence: the pid is gone, or its start time now differs from the recorded one.
/// A live process whose start time cannot be read (`None`) is NOT an exit (senpi `ProcessIdentityUnreadableError`).
pub fn exited_now(
    pid: u32,
    recorded_start: Option<&str>,
    is_live: impl Fn(u32) -> bool,
    read_start: impl Fn(u32) -> Option<String>,
) -> bool {
    if !is_live(pid) {
        return true;
    }
    let Some(recorded) = recorded_start else {
        return false;
    };
    read_start(pid).is_some_and(|live| live != recorded)
}
/// A generation that left between the proof and the signal is already drained (ESRCH).
fn signal_drain(pid: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        crate::host_stop::signal_generation(pid, rustix::process::Signal::USR1)
            .map(|_| ())
            .map_err(io::Error::from)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn a_held_marker_settles_the_wait_at_once_and_a_missing_one_is_unread() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("drain-held.json");
        assert!(!drain_held_reported(&file));
        std::fs::write(&file, "{not json").unwrap();
        assert!(!drain_held_reported(&file));
        crate::host_stop_intent::write_drain_held(&file, 99).unwrap();
        assert!(drain_held_reported(&file));
        let started = tokio::time::Instant::now();
        wait_for_held(&file, std::process::id()).await;
        assert_eq!(started.elapsed(), Duration::ZERO);
    }
    #[tokio::test(start_paused = true)]
    async fn a_missing_held_marker_waits_the_held_bound_while_the_generation_lives() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("drain-held.json");
        let started = tokio::time::Instant::now();
        wait_for_held(&file, std::process::id()).await;
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(HELD_WAIT_MS), "{waited:?}");
        assert!(
            waited < Duration::from_millis(HELD_WAIT_MS + HELD_POLL_MS),
            "{waited:?}"
        );
    }
    #[tokio::test(start_paused = true)]
    async fn the_held_wait_ends_when_the_marker_appears_or_the_generation_is_gone() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("drain-held.json");
        // No process can hold this pid, so the generation reads as gone.
        let started = tokio::time::Instant::now();
        wait_for_held(&file, u32::MAX).await;
        assert_eq!(started.elapsed(), Duration::ZERO);
        let waiting = tokio::spawn({
            let file = file.clone();
            async move { wait_for_held(&file, std::process::id()).await }
        });
        // Lets the waiter find no marker and arm its first poll before the marker is written.
        tokio::task::yield_now().await;
        crate::host_stop_intent::write_drain_held(&file, 99).unwrap();
        waiting.await.unwrap();
        assert_eq!(started.elapsed(), Duration::from_millis(HELD_POLL_MS));
    }
    #[tokio::test(start_paused = true)]
    async fn only_a_watcher_that_reports_holds_is_waited_for() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths("host.sock", temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        let generation = generation_paths(&paths, "g");
        std::fs::create_dir_all(&generation.dir).unwrap();
        let pid = std::process::id();
        let watch = |record: Value| {
            std::fs::write(&generation.drain_watch_file, record.to_string()).unwrap();
        };
        watch(serde_json::json!({ "pid": pid }));
        let started = tokio::time::Instant::now();
        assert!(ask_through_request(&paths, "g", pid).await.unwrap());
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert!(generation.drain_request_file.exists());
        watch(serde_json::json!({ "pid": pid, "reportsHeld": true }));
        assert!(ask_through_request(&paths, "g", pid).await.unwrap());
        assert!(started.elapsed() >= Duration::from_millis(HELD_WAIT_MS));
    }
    #[test]
    fn generation_ids_reject_traversal_and_bad_leading_characters() {
        assert!(is_generation_id("a1b2-c3.d_e"));
        assert!(!is_generation_id(""));
        assert!(!is_generation_id("-a"));
        assert!(!is_generation_id("a..b"));
        assert!(!is_generation_id("a/b"));
        assert!(!is_generation_id(&"a".repeat(129)));
        assert!(is_generation_id(&"a".repeat(128)));
    }
    #[test]
    fn exit_needs_positive_evidence() {
        assert!(exited_now(7, Some("1"), |_| false, |_| None));
        assert!(!exited_now(7, Some("1"), |_| true, |_| None));
        assert!(!exited_now(7, None, |_| true, |_| Some("2".into())));
        assert!(!exited_now(7, Some("1"), |_| true, |_| Some("1".into())));
        assert!(exited_now(7, Some("1"), |_| true, |_| Some("2".into())));
    }
    #[test]
    fn drain_request_round_trips_and_a_missing_directory_is_not_found() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("drain-request.json");
        write_drain_request(&file, 42, "stop", "operator_drain").unwrap();
        let record: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(
            record["sender"],
            serde_json::json!({"pid":42,"kind":"stop"})
        );
        assert_eq!(record["reason"], "operator_drain");
        assert!(record["nonce"].is_string());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&file).unwrap().permissions().mode() & 0o077,
                0
            );
        }
        let missing = temp.path().join("gone").join("drain-request.json");
        assert_eq!(
            write_drain_request(&missing, 1, "stop", "x")
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn short_wait_finishes_at_its_deadline() {
        let started = tokio::time::Instant::now();
        assert!(!wait_for_exit(std::process::id(), None, 5).await);
        assert_eq!(started.elapsed(), Duration::from_millis(5));
    }
    #[test]
    fn drain_watch_names_a_positive_pid_only() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("watch");
        assert_eq!(read_drain_watch(&file), None);
        std::fs::write(&file, r#"{"pid":9,"at":"x"}"#).unwrap();
        assert_eq!(read_drain_watch(&file), Some(9));
        std::fs::write(&file, r#"{"pid":0}"#).unwrap();
        assert_eq!(read_drain_watch(&file), None);
    }
    #[tokio::test]
    async fn naming_an_invalid_or_unregistered_generation_refuses_unknown_owner() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths("sock", temp.path());
        for named in ["../x", "nope"] {
            let result = drain_host(
                &paths,
                DrainHostOptions {
                    socket: "sock".into(),
                    instance_id: Some(named.into()),
                    wait_ms: None,
                    if_idle: false,
                    timeout_ms: Some(100),
                },
            )
            .await
            .unwrap();
            assert_eq!(
                result,
                DrainHostResult::Refuse {
                    reason: "unknown_owner"
                }
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drain_refuses_a_process_that_exits_during_the_host_probe() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let temp = tempfile::tempdir().unwrap();
        let socket_path = temp.path().join("host.sock");
        let socket = socket_path.to_str().unwrap();
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths(socket, temp.path());
        let generation = generation_paths(&paths, "g");
        std::fs::create_dir_all(&generation.dir).unwrap();

        let mut child = tokio::process::Command::new("sh")
            .args(["-c", "read value || :"])
            .stdin(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let start = read_process_start_time(pid).expect("child process identity");
        let stdin = child.stdin.take().unwrap();
        std::fs::write(
            &generation.pid_file,
            serde_json::json!({
                "pid":pid,"processStartTime":start,"socket":socket,"generation":1
            })
            .to_string(),
        )
        .unwrap();

        let serve = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = tokio::io::BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            drop(stdin);
            child.wait().await.unwrap();
            stream
                .write_all(
                    format!(
                        "{}\n",
                        serde_json::json!({
                            "id":request["id"],
                            "type":"response",
                            "success":true,
                            "data":{"serverVersion":"test","instanceId":"g","capabilities":["generation_handoff"]}
                        })
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let result = drain_host(
            &paths,
            DrainHostOptions {
                socket: socket.into(),
                instance_id: Some("g".into()),
                wait_ms: None,
                if_idle: false,
                timeout_ms: Some(5_000),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            result,
            DrainHostResult::Refuse {
                reason: "unknown_owner"
            }
        );
        serve.await.unwrap();
    }

    /// One conditional-drain rig: a named generation registered for `socket`, answered by one socket server.
    #[cfg(unix)]
    async fn conditional_rig(
        temp: &std::path::Path,
        reply: Value,
    ) -> (crate::host_daemon_paths::HostDaemonPaths, String) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        // Each rig keeps its listener alive in a spawned accept loop, so every rig binds its own socket name.
        static RIGS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let rig = RIGS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let socket_path = temp.join(format!("host-{rig}.sock"));
        let socket = socket_path.to_str().unwrap().to_owned();
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths(&socket, temp);
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        let generation = generation_paths(&paths, "g");
        std::fs::create_dir_all(&generation.dir).unwrap();
        std::fs::write(
            &generation.pid_file,
            serde_json::json!({
                "pid":std::process::id(),
                "processStartTime":read_process_start_time(std::process::id()),
                "socket":socket,"generation":1
            })
            .to_string(),
        )
        .unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let reply = reply.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = tokio::io::BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let request: Value = serde_json::from_str(&line).unwrap();
                        let mut answer = reply.clone();
                        answer["id"] = request["id"].clone();
                        write.write_all(format!("{answer}\n").as_bytes()).await.ok();
                    }
                });
            }
        });
        (paths, socket)
    }

    // senpi#6819: a conditional drain asks the host over the socket and refuses with the host's reason; a host that
    // does not answer as drained is `drain_unsupported`, never an assumed idle.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_conditional_drain_refuses_with_the_hosts_reason() {
        let temp = tempfile::tempdir().unwrap();
        for (reply, reason) in [
            (
                serde_json::json!({"type":"response","command":"drain_if_idle","success":true,"data":{"action":"refuse","reason":"host_busy"}}),
                "host_busy",
            ),
            (
                serde_json::json!({"type":"response","command":"drain_if_idle","success":true,"data":{"action":"refuse","reason":"host_attached"}}),
                "host_attached",
            ),
            (
                serde_json::json!({"type":"response","command":"drain_if_idle","success":true,"data":{"action":"refuse","reason":"unknown_owner"}}),
                "unknown_owner",
            ),
            (
                serde_json::json!({"type":"response","command":"get_protocol_info","success":true,"data":{}}),
                "drain_unsupported",
            ),
        ] {
            let (paths, socket) = conditional_rig(temp.path(), reply).await;
            let result = drain_host(
                &paths,
                DrainHostOptions {
                    socket,
                    instance_id: Some("g".into()),
                    wait_ms: None,
                    if_idle: true,
                    timeout_ms: Some(5_000),
                },
            )
            .await
            .unwrap();
            assert_eq!(result, DrainHostResult::Refuse { reason });
        }
        let (paths, socket) = conditional_rig(
            temp.path(),
            serde_json::json!({"type":"response","command":"drain_if_idle","success":true,"data":{"action":"drained"}}),
        )
        .await;
        let result = drain_host(
            &paths,
            DrainHostOptions {
                socket,
                instance_id: Some("g".into()),
                wait_ms: None,
                if_idle: true,
                timeout_ms: Some(5_000),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            result,
            DrainHostResult::Drained {
                pid: std::process::id(),
                instance_id: Some("g".into()),
                exited: None,
            }
        );
        // A named generation with no proven owner refuses unknown_owner without asking.
        let result = drain_host(
            &paths,
            DrainHostOptions {
                socket: temp.path().join("absent.sock").to_str().unwrap().into(),
                instance_id: Some("nope".into()),
                wait_ms: None,
                if_idle: true,
                timeout_ms: Some(100),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            result,
            DrainHostResult::Refuse {
                reason: "unknown_owner"
            }
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drain_refuses_a_pointer_whose_socket_answers_as_another_generation() {
        assert_mismatched_generation_is_not_signalled(None).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drain_refuses_a_named_generation_when_another_generation_answers() {
        assert_mismatched_generation_is_not_signalled(Some("current".into())).await;
    }

    #[cfg(unix)]
    async fn assert_mismatched_generation_is_not_signalled(instance_id: Option<String>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let temp = tempfile::tempdir().unwrap();
        let socket_path = temp.path().join("host.sock");
        let socket = socket_path.to_str().unwrap();
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths(socket, temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        let generation = generation_paths(&paths, "current");
        std::fs::create_dir_all(&generation.dir).unwrap();
        std::fs::write(&paths.pointer_file, r#"{"instance_id":"current"}"#).unwrap();

        let mut child = tokio::process::Command::new("sh")
            .args(["-c", "read value || :"])
            .stdin(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let start = read_process_start_time(pid).expect("child process identity");
        let stdin = child.stdin.take().unwrap();
        std::fs::write(
            &generation.pid_file,
            serde_json::json!({
                "pid":pid,"processStartTime":start,"socket":socket,"generation":1
            })
            .to_string(),
        )
        .unwrap();

        let serve = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = tokio::io::BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            stream
                .write_all(
                    format!(
                        "{}\n",
                        serde_json::json!({
                            "id":request["id"],
                            "type":"response",
                            "success":true,
                            "data":{"serverVersion":"test","instanceId":"other","capabilities":["generation_handoff"]}
                        })
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let result = drain_host(
            &paths,
            DrainHostOptions {
                socket: socket.into(),
                instance_id,
                wait_ms: None,
                if_idle: false,
                timeout_ms: Some(5_000),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            result,
            DrainHostResult::Refuse {
                reason: "drain_unsupported"
            }
        );
        drop(stdin);
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(
            status.success(),
            "the mismatched process must not be signalled"
        );
        serve.await.unwrap();
    }
}
