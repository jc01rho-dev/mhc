#[cfg(unix)]
pub fn signal_generation(
    pid: u32,
    signal: rustix::process::Signal,
) -> Result<bool, rustix::io::Errno> {
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return Ok(false);
    };
    match rustix::process::kill_process(pid, signal) {
        Ok(()) => Ok(true),
        Err(error) if error == rustix::io::Errno::SRCH => Ok(false),
        Err(error) => Err(error),
    }
}
/// Windows `process.kill(pid, "SIGTERM")`: Node maps it to TerminateProcess of that pid alone (no tree).
/// `Ok(false)` when the process is already gone (the ESRCH analogue).
#[cfg(windows)]
pub fn terminate_generation(pid: u32) -> std::io::Result<bool> {
    if pid == 0 {
        return Ok(false);
    }
    let status = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/F"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    if status.success() {
        Ok(true)
    } else if crate::host_reservations::process_is_live(pid) {
        Err(std::io::Error::other(format!(
            "taskkill failed for pid {pid}"
        )))
    } else {
        Ok(false)
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum StopDecision {
    Drain,
    Stop,
    Refuse(&'static str),
}
#[derive(Debug, PartialEq, Eq)]
pub enum StopHostResult {
    Drained { pid: u32 },
    Stopped { pid: u32 },
    Refuse { reason: &'static str },
}
/// What `stop_host_with` did: the drain answer in full (instance id, `exited`), a hard stop, or a refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopHostOutcome {
    Drain(crate::host_stop_drain::DrainHostResult),
    Stopped { pid: u32 },
    Refuse { reason: &'static str },
}
/// Senpi `StopHostOptions`.
#[derive(Debug, Clone, Default)]
pub struct StopHostOptions {
    pub socket: String,
    pub agent_dir: Option<std::path::PathBuf>,
    /// Ask the host to finish its work and exit instead of terminating it.
    pub drain: bool,
    /// With `drain`: the generation to ask, by instance id, instead of the one the pointer names.
    pub instance_id: Option<String>,
    /// With `drain`: wait up to this long for the generation to exit, and report `exited`.
    pub wait_ms: Option<u64>,
    /// With a named `drain`: the host refuses a busy or attached generation instead of draining it (senpi#6819).
    pub if_idle: bool,
    /// Terminate even when the host still reports open sessions.
    pub force: bool,
    /// An owner's stop: the supervisor skips the stall wait for its child (senpi#7811). Not with `drain`.
    pub immediate: bool,
    pub timeout_ms: Option<u64>,
    /// Refuse unless the host answers both reads: a caller that judged it idle must not stop it unseen.
    pub require_answer: bool,
    /// Refuse rather than signal a generation other than the one the operator confirmed.
    pub expected_generation: Option<crate::host_stop_generation::HostStopGeneration>,
}
const BOUND_STOP_LOCK_WAIT_MS: u64 = 30_000;
/// Legacy entry: the pre-`StopHostOptions` shape, kept for callers that pass positional flags.
pub async fn stop_host(
    socket: &str,
    agent_dir: &std::path::Path,
    drain: bool,
    force: bool,
    timeout_ms: u64,
) -> std::io::Result<StopHostResult> {
    let outcome = stop_host_with(StopHostOptions {
        socket: socket.into(),
        agent_dir: Some(agent_dir.into()),
        drain,
        force,
        timeout_ms: Some(timeout_ms),
        ..Default::default()
    })
    .await?;
    Ok(match outcome {
        StopHostOutcome::Drain(crate::host_stop_drain::DrainHostResult::Drained {
            pid, ..
        }) => StopHostResult::Drained { pid },
        StopHostOutcome::Drain(crate::host_stop_drain::DrainHostResult::Refuse { reason })
        | StopHostOutcome::Refuse { reason } => StopHostResult::Refuse { reason },
        StopHostOutcome::Stopped { pid } => StopHostResult::Stopped { pid },
    })
}
/// Ends a running generation. `drain` is always permitted - it ends no work - while a hard stop requires either an
/// empty host or `force`, so an operator never silently kills another client's sessions.
pub async fn stop_host_with(options: StopHostOptions) -> std::io::Result<StopHostOutcome> {
    // An owner's immediate stop is a hard stop: it ends the turn now and never drains (senpi#7811). The CLI parser
    // refuses the pair too, but the core API is the contract every caller shares, so it refuses here as well.
    if options.immediate && options.drain {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "stopHost: immediate is for a hard stop and cannot be combined with drain",
        ));
    }
    // A binding names the generation a HARD stop may signal; a drain targets its own instance and must not hold the lock.
    if options.expected_generation.is_some() && options.drain {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "stopHost: expectedGeneration binds a hard stop and cannot be combined with drain",
        ));
    }
    if options.expected_generation.is_none() {
        return stop_host_locked(options).await;
    }
    // Conditional operator stops take the endpoint's ensure lock so ensure/handoff cannot publish a different
    // generation between the check and the signal.
    let agent_dir = options
        .agent_dir
        .clone()
        .unwrap_or_else(|| maho_core::config::get_agent_dir().into());
    let paths = crate::host_daemon_paths::create_host_daemon_paths(&options.socket, &agent_dir);
    crate::host_daemon_paths::create_daemon_directories(&paths).map_err(|error| error.source)?;
    let retries = crate::ownership_safe_lock::LockRetries {
        retries: u32::try_from(BOUND_STOP_LOCK_WAIT_MS / 100).unwrap_or(300),
        ..Default::default()
    };
    let mut lock =
        crate::ownership_safe_lock::acquire_ownership_safe_lock(&paths.lock_file, retries)
            .await
            .map_err(std::io::Error::other)?;
    let result = stop_host_locked(options).await;
    lock.release().map_err(std::io::Error::other)?;
    result
}
/// What `stop_all_hosts` did: every proven generation signalled and named, or a refusal before any signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopAllHostsOutcome {
    StoppedAll(crate::host_stop_all::StopAllResult),
    Refuse { reason: &'static str },
}
/// Hard-stops every proven live generation of the endpoint, not only the current one (senpi#8511), behind the same
/// occupancy gate as a single hard stop. Under the ensure lock, so an ensure or handoff cannot publish a generation
/// this stop never sees. Only `socket`, `agent_dir`, `force`, `immediate` and `timeout_ms` apply: no named, bound or
/// drained generation.
pub async fn stop_all_hosts(options: StopHostOptions) -> std::io::Result<StopAllHostsOutcome> {
    let agent_dir = options
        .agent_dir
        .clone()
        .unwrap_or_else(|| maho_core::config::get_agent_dir().into());
    let paths = crate::host_daemon_paths::create_host_daemon_paths(&options.socket, &agent_dir);
    crate::host_daemon_paths::create_daemon_directories(&paths).map_err(|error| error.source)?;
    let retries = crate::ownership_safe_lock::LockRetries {
        retries: u32::try_from(BOUND_STOP_LOCK_WAIT_MS / 100).unwrap_or(300),
        ..Default::default()
    };
    let mut lock =
        crate::ownership_safe_lock::acquire_ownership_safe_lock(&paths.lock_file, retries)
            .await
            .map_err(std::io::Error::other)?;
    let result = stop_all_locked(&paths, &options).await;
    lock.release().map_err(std::io::Error::other)?;
    result
}
async fn stop_all_locked(
    paths: &crate::host_daemon_paths::HostDaemonPaths,
    options: &StopHostOptions,
) -> std::io::Result<StopAllHostsOutcome> {
    // A forced stop does not ask the host: an overloaded, busy, unavailable or auth-refusing endpoint would refuse
    // the probe and keep every generation alive, when the force path only reads the disk records.
    if !options.force {
        let timeout_ms = options.timeout_ms.unwrap_or(10_000);
        let host =
            match crate::host_probe::probe_protocol_info_or_refusal(&options.socket, timeout_ms)
                .await
            {
                Ok(host) => host,
                Err(refusal) => {
                    return Ok(StopAllHostsOutcome::Refuse {
                        reason: refusal.code,
                    });
                }
            };
        let sessions = if host.is_some() {
            crate::host_probe::probe_session_count(&options.socket, timeout_ms).await
        } else {
            None
        };
        if let Some(reason) = crate::host_stop_all::all_generations_occupancy(
            &crate::host_generations::read_generation_rows(paths)?,
            host.is_some(),
            sessions,
        ) {
            return Ok(StopAllHostsOutcome::Refuse { reason });
        }
    }
    #[cfg(unix)]
    let signal =
        |pid| signal_generation(pid, rustix::process::Signal::TERM).map_err(std::io::Error::from);
    #[cfg(windows)]
    let signal = terminate_generation;
    #[cfg(not(any(unix, windows)))]
    let signal = |_pid: u32| -> std::io::Result<bool> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "stopping hosts is unsupported on this platform",
        ))
    };
    crate::host_stop_all::stop_all_generations(paths, &options.socket, options.immediate, signal)
        .map(StopAllHostsOutcome::StoppedAll)
}
fn generation_refusal(
    matched: crate::host_stop_generation::StopGenerationMatch,
) -> Option<StopHostOutcome> {
    use crate::host_stop_generation::StopGenerationMatch;
    match matched {
        StopGenerationMatch::Stale => Some(StopHostOutcome::Refuse {
            reason: "stale_generation",
        }),
        StopGenerationMatch::Unprovable => Some(StopHostOutcome::Refuse {
            reason: "unknown_owner",
        }),
        _ => None,
    }
}
/// Refuses a binding the endpoint no longer matches, before any probe or census: a caller learns its confirmation
/// is stale rather than that the host it no longer names is busy (senpi `staleStopGeneration`).
pub fn stale_stop_generation(
    socket: &str,
    agent_dir: Option<&std::path::Path>,
    expected: &crate::host_stop_generation::HostStopGeneration,
) -> std::io::Result<Option<StopHostOutcome>> {
    let agent_dir = agent_dir.map_or_else(
        || std::path::PathBuf::from(maho_core::config::get_agent_dir()),
        std::path::Path::to_path_buf,
    );
    let paths = crate::host_daemon_paths::create_host_daemon_paths(socket, &agent_dir);
    let registered = crate::host_daemon_registration::read_host_registration(&paths)?;
    Ok(generation_refusal(
        crate::host_stop_generation::compare_stop_generation(registered.as_ref(), expected),
    ))
}
/// The confirmed generation re-read after the probes, and the only pid/instance the stop may signal: the expected
/// identity itself, never a registration read that was not compared with it.
fn rechecked_target(
    paths: &crate::host_daemon_paths::HostDaemonPaths,
    socket: &str,
    expected: &crate::host_stop_generation::HostStopGeneration,
    host: Option<&crate::host_protocol_info::HostProtocolInfo>,
) -> std::io::Result<Result<(u32, String), Option<StopHostOutcome>>> {
    rechecked_target_with(
        paths,
        socket,
        expected,
        host,
        crate::host_stop_start_time::process_start_time_is_unreadable(),
    )
}
fn rechecked_target_with(
    paths: &crate::host_daemon_paths::HostDaemonPaths,
    socket: &str,
    expected: &crate::host_stop_generation::HostStopGeneration,
    host: Option<&crate::host_protocol_info::HostProtocolInfo>,
    start_time_unreadable: bool,
) -> std::io::Result<Result<(u32, String), Option<StopHostOutcome>>> {
    use crate::host_stop_generation::StopGenerationMatch;
    let current = crate::host_daemon_registration::read_host_registration(paths)?;
    let matched = crate::host_stop_generation::compare_stop_generation_with(
        current.as_ref(),
        expected,
        start_time_unreadable,
    );
    if let Some(refusal) = generation_refusal(matched) {
        return Ok(Err(Some(refusal)));
    }
    if matched == StopGenerationMatch::Proven
        && crate::host_daemon_registration::proven_owner(current.as_ref(), socket).is_none()
    {
        return Ok(Err(None));
    }
    if matched == StopGenerationMatch::BoundWithoutStartTime {
        // No start time was recorded (Windows), so prove the same process another way before signalling: this endpoint,
        // a live process that started before it wrote this registration, and, when the host answered, the confirmed instance.
        if current
            .as_ref()
            .and_then(|current| current.socket.as_deref())
            .is_some_and(|recorded| {
                crate::host_ensure::normalize_socket_path(recorded)
                    != crate::host_ensure::normalize_socket_path(socket)
            })
        {
            return Ok(Err(None));
        }
        if !crate::host_stop_start_time::started_before_registration(
            expected.pid,
            &crate::host_daemon_paths::generation_paths(paths, &expected.instance_id).pid_file,
        ) {
            return Ok(Err(None));
        }
        if let Some(host) = host {
            let Some(instance) = host.instance_id.as_deref() else {
                return Ok(Err(None));
            };
            if instance != expected.instance_id {
                return Ok(Err(Some(StopHostOutcome::Refuse {
                    reason: "stale_generation",
                })));
            }
        }
    }
    Ok(Ok((expected.pid, expected.instance_id.clone())))
}
async fn stop_host_locked(options: StopHostOptions) -> std::io::Result<StopHostOutcome> {
    let agent_dir = options
        .agent_dir
        .clone()
        .unwrap_or_else(|| maho_core::config::get_agent_dir().into());
    let paths = crate::host_daemon_paths::create_host_daemon_paths(&options.socket, &agent_dir);
    // A pointer an earlier prune dropped is given back to the one proven live generation (senpi#1911).
    crate::host_pointer_election::elect_pointer(&paths, &options.socket, true);
    let timeout_ms = options
        .timeout_ms
        .unwrap_or(crate::host_stop_drain::DEFAULT_DRAIN_PROBE_TIMEOUT_MS);
    let expected = options.expected_generation.as_ref();
    if let Some(expected) = expected {
        let registered = crate::host_daemon_registration::read_host_registration(&paths)?;
        if let Some(refusal) = generation_refusal(
            crate::host_stop_generation::compare_stop_generation(registered.as_ref(), expected),
        ) {
            return Ok(refusal);
        }
    }
    if options.drain {
        let result = crate::host_stop_drain::drain_host(
            &paths,
            crate::host_stop_drain::DrainHostOptions {
                socket: options.socket.clone(),
                instance_id: options.instance_id.clone(),
                wait_ms: options.wait_ms,
                if_idle: options.if_idle,
                timeout_ms: Some(timeout_ms),
            },
        )
        .await?;
        return Ok(StopHostOutcome::Drain(result));
    }
    let owner = if expected.is_none() {
        crate::host_daemon_registration::proven_owner(
            crate::host_daemon_registration::read_host_registration(&paths)?.as_ref(),
            &options.socket,
        )
        .map(|owner| (owner.pid, owner.instance_id.clone()))
    } else {
        None
    };
    if expected.is_none() && owner.is_none() {
        return Ok(StopHostOutcome::Refuse {
            reason: "unknown_owner",
        });
    }
    // A host that answered but could not be proven is never signalled (senpi#7568).
    let host = match crate::host_probe::probe_protocol_info_or_refusal(&options.socket, timeout_ms)
        .await
    {
        Ok(host) => host,
        Err(refusal) => {
            return Ok(StopHostOutcome::Refuse {
                reason: refusal.code,
            });
        }
    };
    // A hard stop ends whatever the host is doing, including work that belongs to other clients: it is allowed only
    // against a host that reports nothing open, or by an explicit override.
    let sessions = crate::host_probe::probe_session_count(&options.socket, timeout_ms).await;
    if !options.force && host.is_some() && sessions.is_some_and(|sessions| sessions > 0) {
        return Ok(StopHostOutcome::Refuse {
            reason: "sessions_live",
        });
    }
    if options.require_answer && (host.is_none() || sessions.is_none()) {
        return Ok(StopHostOutcome::Refuse {
            reason: "sessions_live",
        });
    }
    let (pid, instance_id) = match expected {
        None => match owner {
            Some(owner) => owner,
            None => {
                return Ok(StopHostOutcome::Refuse {
                    reason: "unknown_owner",
                });
            }
        },
        Some(expected) => match rechecked_target(&paths, &options.socket, expected, host.as_ref())?
        {
            Ok(target) => target,
            Err(Some(refusal)) => return Ok(refusal),
            Err(None) => {
                return Ok(StopHostOutcome::Refuse {
                    reason: "unknown_owner",
                });
            }
        },
    };
    let generation = crate::host_daemon_paths::generation_paths(&paths, &instance_id);
    #[cfg(unix)]
    let legacy = legacy_supervisor_target(&paths, &instance_id, &options.socket, pid)?;
    #[cfg(not(unix))]
    let signal_pid = pid;
    let write_intent = |target_pid| {
        crate::host_stop_intent::write_stop_intent(
            &generation,
            &crate::host_stop_intent::HostStopIntent {
                sender: crate::host_stop_intent::HostStopSender {
                    pid: std::process::id(),
                    kind: "stop".into(),
                    generation: None,
                },
                chain: None,
                target_pid,
                reason: "operator_stop".into(),
                signal: "SIGTERM".into(),
                at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                immediate: options.immediate,
            },
            |line| crate::host_supervisor_log::write_stderr_line(&line),
        );
    };
    #[cfg(unix)]
    {
        let stopped = signal_stop_target(
            (pid, legacy.as_ref().map(|(supervisor, _)| *supervisor)),
            |target| {
                write_intent(target);
                signal_generation(target, rustix::process::Signal::TERM)
                    .map_err(std::io::Error::from)
            },
            || {
                let Some((_, start_time)) = &legacy else {
                    return Ok(false);
                };
                let current = crate::host_daemon_registration::read_generation_registration(
                    &paths,
                    &instance_id,
                )?;
                Ok(registered_child_matches(
                    current.as_ref(),
                    (&options.socket, pid, start_time),
                ))
            },
        )?;
        let Some((signal_pid, delivered)) = stopped else {
            return Ok(StopHostOutcome::Refuse {
                reason: "unknown_owner",
            });
        };
        // A signal is not an exit: only the supervisor may release ownership after reaping its host.
        if !delivered {
            crate::host_daemon_registration::release_generation(&paths, &instance_id, pid)?;
        }
        Ok(StopHostOutcome::Stopped { pid: signal_pid })
    }
    #[cfg(windows)]
    {
        write_intent(signal_pid);
        let delivered = terminate_generation(pid)?;
        if !delivered {
            crate::host_daemon_registration::release_generation(&paths, &instance_id, pid)?;
        }
        Ok(StopHostOutcome::Stopped { pid })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pid, instance_id, signal_pid, write_intent);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "stopping hosts is unsupported on this platform",
        ))
    }
}

/// Earlier supervisors could publish the internal child's PID as the public owner.
/// Redirect only when this generation's child record, watcher and proven writer agree.
#[cfg(unix)]
fn signal_stop_target(
    pids: (u32, Option<u32>),
    signal: impl Fn(u32) -> std::io::Result<bool>,
    child_matches: impl Fn() -> std::io::Result<bool>,
) -> std::io::Result<Option<(u32, bool)>> {
    let (child, supervisor) = pids;
    let target = supervisor.unwrap_or(child);
    if signal(target)? {
        return Ok(Some((target, true)));
    }
    if target == child {
        return Ok(Some((child, false)));
    }
    if !child_matches()? {
        return Ok(None);
    }
    Ok(Some((child, signal(child)?)))
}

#[cfg(unix)]
fn registered_child_matches(
    registered: Option<&crate::host_daemon_registration::RegisteredHost>,
    expected: (&str, u32, &str),
) -> bool {
    let (socket, pid, start_time) = expected;
    crate::host_daemon_registration::proven_owner(registered, socket).is_some_and(|owner| {
        owner.pid == pid && owner.process_start_time.as_deref() == Some(start_time)
    })
}

#[cfg(unix)]
fn legacy_supervisor_target(
    paths: &crate::host_daemon_paths::HostDaemonPaths,
    instance_id: &str,
    socket: &str,
    pid: u32,
) -> std::io::Result<Option<(u32, String)>> {
    let registration =
        crate::host_daemon_registration::read_generation_registration(paths, instance_id)?;
    let Some(owner) = crate::host_daemon_registration::proven_owner(registration.as_ref(), socket)
        .filter(|owner| owner.pid == pid)
    else {
        return Ok(None);
    };
    let generation = crate::host_daemon_paths::generation_paths(paths, instance_id);
    let marker = crate::host_stop_drain::read_drain_watch(&generation.drain_watch_file);
    let child = crate::host_daemon_state::read_file_or_undefined(&generation.child_pid_file)?;
    let child = crate::host_daemon_state::parse_json(child.as_deref());
    let supervisor = legacy_supervisor_pid(
        owner,
        marker,
        child.as_ref(),
        crate::host_reservations::read_process_start_time,
    );
    Ok(supervisor.and_then(|supervisor| {
        owner
            .process_start_time
            .as_ref()
            .map(|start| (supervisor, start.clone()))
    }))
}

#[cfg(unix)]
fn legacy_supervisor_pid(
    owner: &crate::host_daemon_registration::RegisteredHost,
    marker: Option<u32>,
    child: Option<&serde_json::Map<String, serde_json::Value>>,
    start_time: impl Fn(u32) -> Option<String>,
) -> Option<u32> {
    let supervisor = marker.filter(|pid| *pid != owner.pid)?;
    let child = child?;
    let writer = owner.writer.as_ref()?;
    let recorded_child = child.get("processStartTime")?.as_str()?;
    let recorded_writer = writer["startTime"].as_str()?;
    (child.get("pid")?.as_u64() == Some(u64::from(owner.pid))
        && owner.process_start_time.as_deref() == Some(recorded_child)
        && writer["pid"].as_u64() == Some(u64::from(supervisor))
        && start_time(supervisor).as_deref() == Some(recorded_writer))
    .then_some(supervisor)
}
pub fn stop_decision(
    owner_proven: bool,
    drain: bool,
    force: bool,
    handoff_capable: bool,
    host_answered: bool,
    sessions: Option<usize>,
) -> StopDecision {
    if !owner_proven {
        return StopDecision::Refuse("unknown_owner");
    }
    if drain {
        return if !handoff_capable {
            StopDecision::Refuse("drain_unsupported")
        } else {
            StopDecision::Drain
        };
    }
    if !force && host_answered && sessions.is_some_and(|sessions| sessions > 0) {
        return StopDecision::Refuse("sessions_live");
    }
    StopDecision::Stop
}
#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn forced_stop_all_does_not_probe_an_unresponsive_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("host.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let options = StopHostOptions {
            socket: socket.to_string_lossy().into_owned(),
            agent_dir: Some(dir.path().to_path_buf()),
            force: true,
            timeout_ms: Some(10_000),
            ..Default::default()
        };
        let outcome =
            tokio::time::timeout(std::time::Duration::from_secs(2), stop_all_hosts(options))
                .await
                .expect("forced stop must not wait for a socket reply")
                .unwrap();
        assert!(matches!(outcome, StopAllHostsOutcome::StoppedAll(_)));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
    #[tokio::test]
    async fn a_bound_stop_cannot_be_combined_with_drain() {
        let error = stop_host_with(StopHostOptions {
            socket: "s".into(),
            drain: true,
            expected_generation: Some(crate::host_stop_generation::HostStopGeneration {
                instance_id: "i".into(),
                generation: 0,
                pid: 1,
                process_start_time: None,
            }),
            ..Default::default()
        })
        .await
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("cannot be combined with drain"));
    }
    // senpi#7811: an owner's immediate stop is a hard stop; the core API refuses the pair even without the CLI parser.
    #[tokio::test]
    async fn an_immediate_stop_cannot_be_combined_with_drain() {
        let error = stop_host_with(StopHostOptions {
            socket: "s".into(),
            drain: true,
            immediate: true,
            ..Default::default()
        })
        .await
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("immediate is for a hard stop"));
    }
    fn bound_record(
        socket: &str,
        temp: &std::path::Path,
    ) -> crate::host_daemon_paths::HostDaemonPaths {
        let paths = crate::host_daemon_paths::create_host_daemon_paths(socket, temp);
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        crate::host_daemon_registration::write_host_registration(
            &paths,
            &crate::host_daemon_registration::HostRegistration {
                pid: std::process::id(),
                process_start_time: None,
                socket: socket.into(),
                instance_id: "i".into(),
                generation: 1.0,
                launch_profile_id: String::new(),
                build: None,
            },
        )
        .unwrap();
        paths
    }
    #[test]
    fn a_bound_stop_holds_when_the_answer_names_no_instance_and_refuses_another() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("host.sock");
        let socket = socket.to_str().unwrap();
        let paths = bound_record(socket, temp.path());
        let expected = crate::host_stop_generation::HostStopGeneration {
            instance_id: "i".into(),
            generation: 1,
            pid: std::process::id(),
            process_start_time: None,
        };
        let other = crate::host_protocol_info::parse_host_protocol_info(
            &serde_json::json!({"protocolVersion":1,"serverVersion":"1","capabilities":[],"instanceId":"other"}),
        )
        .unwrap();
        let silent = crate::host_protocol_info::parse_host_protocol_info(
            &serde_json::json!({"protocolVersion":1,"serverVersion":"1","capabilities":[]}),
        )
        .unwrap();
        assert_eq!(
            rechecked_target_with(&paths, socket, &expected, Some(&other), true).unwrap(),
            Err(Some(StopHostOutcome::Refuse {
                reason: "stale_generation"
            }))
        );
        assert_eq!(
            rechecked_target_with(&paths, socket, &expected, Some(&silent), true).unwrap(),
            Err(None)
        );
        assert_eq!(
            rechecked_target_with(&paths, socket, &expected, None, true).unwrap(),
            Ok((std::process::id(), "i".to_owned()))
        );
    }
    #[test]
    fn an_endpoint_nobody_registered_is_stale_for_a_bound_stop() {
        let temp = tempfile::tempdir().unwrap();
        let expected = crate::host_stop_generation::HostStopGeneration {
            instance_id: "i".into(),
            generation: 0,
            pid: 1,
            process_start_time: None,
        };
        assert_eq!(
            stale_stop_generation("missing", Some(temp.path()), &expected).unwrap(),
            Some(StopHostOutcome::Refuse {
                reason: "stale_generation"
            })
        );
    }
    #[test]
    fn guards_owner_before_signal_and_live_sessions_before_hard_stop() {
        assert_eq!(
            stop_decision(false, true, true, true, true, Some(1)),
            StopDecision::Refuse("unknown_owner")
        );
        assert_eq!(
            stop_decision(true, true, false, false, true, Some(0)),
            StopDecision::Refuse("drain_unsupported")
        );
        assert_eq!(
            stop_decision(true, false, false, true, true, Some(1)),
            StopDecision::Refuse("sessions_live")
        );
        assert_eq!(
            stop_decision(true, true, false, true, true, Some(1)),
            StopDecision::Drain
        );
        assert_eq!(
            stop_decision(true, false, true, true, true, Some(1)),
            StopDecision::Stop
        );
    }
    #[cfg(unix)]
    #[test]
    fn process_gone_is_already_stopped() {
        assert!(!signal_generation(0, rustix::process::Signal::TERM).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn vanished_supervisor_falls_back_only_to_a_reproven_child() {
        let signals = std::cell::RefCell::new(Vec::new());
        let result = signal_stop_target(
            (42, Some(41)),
            |pid| {
                signals.borrow_mut().push(pid);
                Ok(pid == 42)
            },
            || Ok(true),
        )
        .unwrap();
        assert_eq!(result, Some((42, true)));
        assert_eq!(*signals.borrow(), vec![41, 42]);

        let signals = std::cell::RefCell::new(Vec::new());
        let result = signal_stop_target(
            (42, Some(41)),
            |pid| {
                signals.borrow_mut().push(pid);
                Ok(false)
            },
            || Ok(false),
        )
        .unwrap();
        assert_eq!(result, None);
        assert_eq!(*signals.borrow(), vec![41]);
    }

    #[cfg(unix)]
    #[test]
    fn delivered_supervisor_signal_never_falls_back_to_the_child() {
        let result = signal_stop_target(
            (42, Some(41)),
            |_| Ok(true),
            || panic!("an acknowledged supervisor does not require fallback"),
        )
        .unwrap();
        assert_eq!(result, Some((41, true)));
    }

    #[cfg(unix)]
    #[test]
    fn fallback_rechecks_the_original_child_start_time_and_socket() {
        let pid = std::process::id();
        let start = crate::host_reservations::read_process_start_time(pid).unwrap();
        let owner = crate::host_daemon_registration::RegisteredHost {
            pid,
            process_start_time: Some(start.clone()),
            socket: Some("/rpc.sock".into()),
            instance_id: "generation".into(),
            generation: 1.0,
            writer: None,
        };
        assert!(registered_child_matches(
            Some(&owner),
            ("/rpc.sock", pid, &start)
        ));
        assert!(!registered_child_matches(
            Some(&owner),
            ("/rpc.sock", pid, "different-start")
        ));
        assert!(!registered_child_matches(
            Some(&owner),
            ("/other.sock", pid, &start)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn child_registration_redirects_stop_only_to_the_same_live_supervisor() {
        use serde_json::json;
        let owner = crate::host_daemon_registration::RegisteredHost {
            pid: 42,
            process_start_time: Some("1795588516.204640".into()),
            socket: Some("/rpc.sock".into()),
            instance_id: "generation".into(),
            generation: 0.0,
            writer: Some(json!({"pid":41,"startTime":"1795588516.195258"})),
        };
        let child = json!({"pid":42,"processStartTime":"1795588516.204640"});
        let current = |pid| (pid == 41).then(|| "1795588516.195258".into());
        assert_eq!(
            legacy_supervisor_pid(&owner, Some(41), child.as_object(), current),
            Some(41)
        );
        assert_eq!(
            legacy_supervisor_pid(&owner, Some(41), child.as_object(), |_| Some(
                "1795588517.000000".into()
            )),
            None
        );
        assert_eq!(
            legacy_supervisor_pid(&owner, Some(44), child.as_object(), current),
            None
        );
        assert_eq!(legacy_supervisor_pid(&owner, Some(41), None, current), None);
    }
}
