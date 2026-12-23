use crate::host_protocol_info::HostProtocolInfo;
pub const HOST_EXIT_OK: i32 = 0;
pub const HOST_EXIT_ERROR: i32 = 1;
pub const HOST_EXIT_USAGE: i32 = 2;
pub const HOST_EXIT_REFUSED: i32 = 3;
pub const HOST_EXIT_FALLBACK: i32 = 4;
pub const HOST_PROBE_TIMEOUT_MS: u64 = 10_000;
/// Which daemon a request is about: the endpoint, and the agent directory holding its state.
pub struct HostTarget {
    pub socket: String,
    pub agent_dir: std::path::PathBuf,
}
#[derive(Debug)]
pub struct HostOutcome {
    pub exit_code: i32,
    pub payload: serde_json::Value,
}
pub struct EnsureRequest {
    pub client: crate::host_decision::HostDecisionClient,
    pub policy: crate::host_decision::HostDecisionPolicy,
    pub launch: crate::host_launch::HostLaunch,
    pub start: crate::host_ensure::HostStartOptions,
    pub handoff: crate::host_handoff::HandoffOptions,
    pub env_keys: Vec<String>,
}
/// One host request, performed: ensure a daemon, report one, stop one, or hand one off.
pub enum HostRequest {
    Ensure {
        target: HostTarget,
        request: Box<EnsureRequest>,
    },
    Status {
        target: HostTarget,
        include_workers: bool,
        /// Every endpoint under `target.agent_dir` (its socket is ignored), read without pruning.
        all: bool,
    },
    Stop {
        target: HostTarget,
        drain: bool,
        /// With `drain` and `instance_id`: the host refuses a busy or attached generation (senpi#6819).
        if_idle: bool,
        force: bool,
        /// An owner's stop: no stall wait for the host child (senpi#7811).
        immediate: bool,
        /// The registration the operator saw and authorized; a stop refuses with `stale_generation` before probing when it no longer matches.
        expected_generation: Option<HostStopGeneration>,
        /// With `drain`: the generation to drain, by instance id (senpi#3653).
        instance_id: Option<String>,
        /// With `drain`: wait up to this long for that generation to exit.
        wait_ms: Option<u64>,
        /// Every live generation of the endpoint, not only the current one (senpi#8511).
        all: bool,
    },
    Handoff {
        target: HostTarget,
        options: Box<crate::host_handoff::HandoffOptions>,
        env_keys: Vec<String>,
        /// The conditional form (`--when idle`): the running host hands over at its next safe idle point.
        handover: Option<crate::host_handover_request::IdleHandoverTerms>,
        /// The runtime build id of the process that would launch the successor; `None` when unreadable.
        client_runtime_build_id: Option<String>,
    },
    /// Removes endpoint state under `agent_dir` only on the three-part evidence (`host_gc.rs`).
    Gc { agent_dir: std::path::PathBuf },
    /// The owner-keyed shard naming contract; contacts no host.
    ShardPath {
        kind: crate::host_endpoints::ShardKind,
        owner: String,
        root: std::path::PathBuf,
    },
}
/// What `run_host_request_with` runs a request under (senpi `runHostRequest`'s options): the explicit key root,
/// and the presenter enrollment channel plus deployment enforcement an ensure or handoff carries.
#[derive(Default)]
pub struct RunHostRequestOptions {
    /// `--rpc-key-root`: credential lookup only; the profile is unchanged.
    pub key_root: Option<std::path::PathBuf>,
    /// `--mcp-presenter-fd 4`: consumed by the one spawn it enrolls; never enrolls on reuse.
    pub presenter_bootstrap: Option<crate::mcp_presenter_wire::BoxedPrivateStream>,
    /// `--mcp-presenter-enforcement`: deployment opt-in, default off for a new host.
    pub mcp_presenter_enforcement: bool,
}
/// senpi `runHostRequest(request, options)`: the request runs inside its key root (`host_request_key_root`) and,
/// for ensure/handoff, with its presenter options in scope.
pub async fn run_host_request_with(
    request: HostRequest,
    options: RunHostRequestOptions,
) -> std::io::Result<HostOutcome> {
    let root =
        crate::host_request_key_root::host_request_key_root(&request, options.key_root.as_deref());
    let presenter = crate::mcp_presenter_bootstrap::PresenterLaunchOptions {
        bootstrap: std::sync::Mutex::new(options.presenter_bootstrap),
        enforcement: options.mcp_presenter_enforcement,
    };
    crate::host_probe::with_rpc_key_root(
        root,
        crate::mcp_presenter_bootstrap::with_presenter_launch(presenter, run_host_request(request)),
    )
    .await
}
pub async fn run_host_request(request: HostRequest) -> std::io::Result<HostOutcome> {
    // A terminal control endpoint belongs to its terminal: ensure, handoff and stop refuse from disk alone.
    let guarded = match &request {
        HostRequest::Ensure { target, .. }
        | HostRequest::Stop { target, .. }
        | HostRequest::Handoff { target, .. } => Some(target),
        _ => None,
    };
    if let Some(target) = guarded
        && crate::host_endpoints::endpoint_kind_of_socket(&target.socket, &target.agent_dir)
            == crate::host_endpoints::EndpointKind::Tui
    {
        return Ok(refusal(
            false,
            None,
            serde_json::Map::from_iter([
                ("reason".into(), "unsupported_endpoint_kind".into()),
                ("socket".into(), target.socket.clone().into()),
                ("endpoint_kind".into(), "tui".into()),
            ]),
        ));
    }
    match request {
        HostRequest::Ensure { target, request } => {
            ensure_outcome(&target.socket, &target.agent_dir, *request).await
        }
        HostRequest::Status {
            target,
            include_workers,
            all,
        } => {
            if all {
                status_all_outcome(&target.agent_dir, include_workers).await
            } else {
                status_outcome(&target.socket, &target.agent_dir, include_workers).await
            }
        }
        HostRequest::Stop {
            target,
            drain,
            if_idle,
            force,
            immediate,
            expected_generation,
            instance_id,
            wait_ms,
            all,
        } => {
            stop_outcome_with(
                &target.socket,
                &target.agent_dir,
                StopOptions {
                    drain,
                    if_idle,
                    force,
                    immediate,
                    expected_generation,
                    instance_id,
                    wait_ms,
                    all,
                },
            )
            .await
        }
        HostRequest::Handoff {
            target,
            options,
            env_keys,
            handover,
            client_runtime_build_id,
        } => match handover {
            None => handoff_outcome(&target.socket, &target.agent_dir, *options, &env_keys).await,
            Some(terms) => {
                crate::host_handover_request::idle_handover_outcome(
                    &target.socket,
                    &target.agent_dir,
                    &options,
                    &terms,
                    client_runtime_build_id.as_deref(),
                )
                .await
            }
        },
        HostRequest::Gc { agent_dir } => Ok(HostOutcome {
            exit_code: HOST_EXIT_OK,
            payload: crate::host_gc::gc_host_endpoints(
                &agent_dir,
                &crate::host_gc::HostGcOptions {
                    stale_engine: Some(Default::default()),
                    ..Default::default()
                },
            )
            .await
            .to_value(),
        }),
        HostRequest::ShardPath { kind, owner, root } => Ok(shard_path_outcome(kind, &owner, &root)),
    }
}
pub async fn ensure_outcome(
    socket: &str,
    agent_dir: &std::path::Path,
    request: EnsureRequest,
) -> std::io::Result<HostOutcome> {
    let client_profile =
        request.client.launch_profile.as_ref().map(|profile| {
            crate::runtime_build_id::RuntimeBuildIdInput::from_profile(&profile.core)
        });
    // senpi 2026.11.23 (upstream 1169f4681): the fallback gate only asks whether the running host can
    // serve this client at all; FallbackReason has no launch-profile case. The full client, profile
    // included, goes to prepare_ensure_host below, which decides reuse versus replace.
    // Where the ensure's time went (senpi#7818): its own steps, each one of a second or more named on stderr the
    // moment it finishes (senpi#7898), and the phases of a generation it started.
    let origin = std::time::Instant::now();
    let mut timer = crate::host_startup_timeline::StepTimer::new(
        move || origin.elapsed().as_secs_f64() * 1000.0,
        |line: &str| crate::host_supervisor_log::write_stderr_line(line),
    );
    let before = timer
        .step(
            "probe_before",
            crate::host_probe::probe_protocol_info(socket, 10000),
        )
        .await;
    if request.policy == crate::host_decision::HostDecisionPolicy::Fallback
        && let crate::host_decision::HostDecision::Fallback { reason, .. } =
            crate::host_decision::decide_host_action(
                &crate::host_decision::HostDecisionClient {
                    launch_profile: None,
                    required_capabilities: crate::host_decision::REQUIRED_HOST_CAPABILITIES
                        .iter()
                        .map(|capability| (*capability).into())
                        .collect(),
                    ..request.client.clone()
                },
                before.as_ref(),
                request.policy,
            )
    {
        let reason = match reason {
            crate::host_decision::FallbackReason::Capability => "capability",
            crate::host_decision::FallbackReason::EngineMismatch => "engine_mismatch",
        };
        return Ok(refusal(
            true,
            before.as_ref(),
            serde_json::Map::from_iter([
                ("reason".into(), reason.into()),
                ("socket".into(), socket.into()),
                ("startup".into(), startup_answer(&timer, &[])),
            ]),
        ));
    }
    let EnsureRequest {
        client,
        policy,
        launch,
        start,
        handoff,
        env_keys,
    } = request;
    let ensured = timer
        .step("ensure", async {
            let prepared =
                crate::host_ensure::prepare_ensure_host(socket, agent_dir, client, policy)
                    .await
                    .map_err(std::io::Error::other)?;
            crate::host_ensure::ensure_prepared_host(
                prepared, socket, agent_dir, &launch, start, handoff,
            )
            .await
        })
        .await?;
    let mut startup = Vec::new();
    let mut presenter_enrollment = None;
    let (pid, reused) = match ensured {
        crate::host_ensure::EnsuredHost::Refused("profile_isolation_unmet") => {
            let error = crate::host_decision::HostEnsureRefusedError::new(
                socket,
                crate::host_decision::HostRefusalReason::ProfileIsolationUnmet,
                before.as_ref(),
            );
            return Ok(refusal(false, before.as_ref(), {
                let mut body = ensure_refusal_body(socket, &error);
                body.insert("detail".into(), error.detail().into());
                body.insert("startup".into(), startup_answer(&timer, &[]));
                body
            }));
        }
        crate::host_ensure::EnsuredHost::Refused(reason) => {
            return Ok(refusal(
                false,
                before.as_ref(),
                serde_json::Map::from_iter([
                    ("reason".into(), reason.into()),
                    ("socket".into(), socket.into()),
                    ("startup".into(), startup_answer(&timer, &[])),
                ]),
            ));
        }
        crate::host_ensure::EnsuredHost::Stopping {
            detail,
            retry_after_ms,
        } => {
            return Ok(refusal(
                false,
                before.as_ref(),
                serde_json::Map::from_iter([
                    ("reason".into(), "host_stopping".into()),
                    ("socket".into(), socket.into()),
                    ("detail".into(), detail.into()),
                    ("retry_after_ms".into(), retry_after_ms.into()),
                ]),
            ));
        }
        crate::host_ensure::EnsuredHost::EndpointOccupied { detail } => {
            return Ok(refusal(
                false,
                before.as_ref(),
                serde_json::Map::from_iter([
                    ("reason".into(), "endpoint_occupied".into()),
                    ("socket".into(), socket.into()),
                    ("detail".into(), detail.into()),
                    ("startup".into(), startup_answer(&timer, &[])),
                ]),
            ));
        }
        crate::host_ensure::EnsuredHost::ForeignWriter(holder) => {
            let error = crate::host_decision::HostEnsureRefusedError::new(
                socket,
                crate::host_decision::HostRefusalReason::ForeignWriter,
                None,
            )
            .with_holder(holder);
            return Ok(refusal(false, before.as_ref(), {
                let mut body = ensure_refusal_body(socket, &error);
                body.insert("startup".into(), startup_answer(&timer, &[]));
                body
            }));
        }
        crate::host_ensure::EnsuredHost::Reused { pid } => (pid, true),
        crate::host_ensure::EnsuredHost::Started(host) => {
            startup = started_startup(host.startup);
            presenter_enrollment = host.presenter_enrollment;
            (host.child.id().unwrap_or_default(), false)
        }
        crate::host_ensure::EnsuredHost::HandedOff(host) => {
            // A handoff started a generation too: its phases are reported and named exactly as a fresh start's
            // (senpi#7818), so a long install_gone replacement does not vanish from `startup`.
            startup = started_startup(host.startup);
            (host.child.id().unwrap_or_default(), false)
        }
    };
    // The CLI ensure gets the same background pass as `ensure_host`: only once it has its host.
    crate::host_gc_pass::schedule_opportunistic_host_gc(
        crate::host_gc_pass::OpportunisticGcOptions::new(agent_dir, socket),
    );
    let host = timer
        .step(
            "probe_after",
            crate::host_probe::probe_protocol_info(socket, 10000),
        )
        .await;
    // Only a spawn grants an environment; a reuse inherited whatever the client that started it did.
    if !reused {
        timer
            .step("env_scope", async {
                let paths = crate::host_daemon_paths::create_host_daemon_paths(socket, agent_dir);
                crate::host_daemon_env::write_daemon_env_keys(&paths, &env_keys)
                    .map_err(|error| error.source)
            })
            .await?;
    }
    let mut payload = identity_payload(socket, pid, host.as_ref());
    add_unit_payload(&mut payload, pid, host.as_ref());
    let client_runtime_build_id = if let Some(input) = client_profile {
        match tokio::task::spawn_blocking(move || {
            crate::runtime_build_id::compute_runtime_build_id(&input)
        })
        .await
        {
            Ok(Ok(id)) => Some(id),
            Ok(Err(error)) => {
                eprintln!("host: runtime identity unreadable: {error}");
                None
            }
            Err(error) => {
                eprintln!("host: runtime identity unavailable: {error}");
                None
            }
        }
    } else {
        None
    };
    // The launch profile's own build id is the more precise answer; without one, keep the running
    // client's build that identity_payload already reported (omo b9a4f146d5).
    if let Some(id) = client_runtime_build_id {
        payload["clientRuntimeBuildId"] = id.into();
    }
    payload["action"] = ensure_action(reused, before.as_ref(), host.as_ref()).into();
    payload["reused"] = reused.into();
    // senpi#4532: a fresh launch that relayed a presenter channel says how its enrollment ended; a reuse, and a
    // launch without an exchange, say nothing.
    if let Some(enrollment) = presenter_enrollment {
        payload["presenterEnrollment"] = enrollment.as_str().into();
    }
    payload["startup"] = startup_answer(&timer, &startup);
    Ok(HostOutcome {
        exit_code: HOST_EXIT_OK,
        payload,
    })
}
pub async fn handoff_outcome(
    socket: &str,
    agent_dir: &std::path::Path,
    options: crate::host_handoff::HandoffOptions,
    env_keys: &[String],
) -> std::io::Result<HostOutcome> {
    let before = crate::host_probe::probe_protocol_info(socket, 10000).await;
    match crate::host_handoff::handoff_host(socket, agent_dir, options).await? {
        Err(result) => Ok(refusal(
            false,
            before.as_ref(),
            serde_json::Map::from_iter([
                ("reason".into(), upgrade_refusal(result.reason).into()),
                ("socket".into(), socket.into()),
                (
                    "detail".into(),
                    result.detail.as_deref().unwrap_or(result.reason).into(),
                ),
                ("upgradeable".into(), result.upgradeable.into()),
            ]),
        )),
        Ok(successor) => {
            let paths = crate::host_daemon_paths::create_host_daemon_paths(socket, agent_dir);
            crate::host_daemon_env::write_daemon_env_keys(&paths, env_keys)
                .map_err(|error| error.source)?;
            let pid = successor.child.id().unwrap_or_default();
            let mut payload = identity_payload(socket, pid, Some(&successor.protocol));
            add_unit_payload(&mut payload, pid, Some(&successor.protocol));
            payload["action"] = "handoff".into();
            payload["reused"] = false.into();
            Ok(HostOutcome {
                exit_code: HOST_EXIT_OK,
                payload,
            })
        }
    }
}
/// The cgroup the host runs in; `lifetime_tied_to` names a unit that is not the host's own scope.
fn add_unit_payload(payload: &mut serde_json::Value, pid: u32, host: Option<&HostProtocolInfo>) {
    let unit = crate::host_unit_placement::read_host_unit(
        pid,
        host.and_then(|host| host.instance_id.as_deref()),
    );
    if let Some(name) = unit
        .as_ref()
        .filter(|unit| !unit.own)
        .and_then(|unit| unit.name.as_deref())
    {
        payload["lifetime_tied_to"] = name.into();
    }
    payload["unit"] = serde_json::json!(unit);
}
/// The registration the operator saw and authorized (senpi `HostStopGeneration`), shared with `host_stop`.
pub use crate::host_stop_generation::{
    HostStopGeneration, StopGenerationMatch, compare_stop_generation,
};
/// The refusal reason for a binding the endpoint no longer matches; `None` when proven or bound (senpi `generationRefusal`).
pub fn generation_refusal(matched: StopGenerationMatch) -> Option<&'static str> {
    match matched {
        StopGenerationMatch::Stale => Some("stale_generation"),
        StopGenerationMatch::Unprovable => Some("unknown_owner"),
        _ => None,
    }
}
/// Refuses a binding the endpoint no longer matches, before any probe or census (senpi `staleStopGeneration`).
pub fn stale_stop_generation(
    socket: &str,
    agent_dir: &std::path::Path,
    expected: &HostStopGeneration,
) -> std::io::Result<Option<&'static str>> {
    let paths = crate::host_daemon_paths::create_host_daemon_paths(socket, agent_dir);
    let registered = crate::host_daemon_registration::read_host_registration(&paths)?;
    Ok(generation_refusal(compare_stop_generation(
        registered.as_ref(),
        expected,
    )))
}
/// The body of an ensure refusal raised as a `HostEnsureRefusedError`: carries `holder` when the error has one.
/// (The Rust error has no caller-supplied detail, so no `detail` key; the standard wording lives in the message.)
pub fn ensure_refusal_body(
    socket: &str,
    error: &crate::host_decision::HostEnsureRefusedError,
) -> serde_json::Map<String, serde_json::Value> {
    let mut body = serde_json::Map::from_iter([
        ("reason".into(), error.reason.as_str().into()),
        ("socket".into(), socket.into()),
    ]);
    if let Some(holder) = &error.holder
        && let Ok(value) = serde_json::to_value(holder)
    {
        body.insert("holder".into(), value);
    }
    body
}
pub fn identity_payload(
    socket: &str,
    pid: u32,
    host: Option<&HostProtocolInfo>,
) -> serde_json::Value {
    let client = crate::host_decision::HostDecisionClient {
        protocol_version: crate::host_decision::HOST_PROTOCOL_VERSION,
        required_capabilities: crate::host_decision::REQUIRED_HOST_CAPABILITIES
            .iter()
            .map(|value| (*value).into())
            .collect(),
        identity: maho_core::engine_build_identity::engine_build_identity().clone(),
        launch_profile: None,
        requires_no_extensions: false,
        started_by_us: false,
        platform: if cfg!(windows) {
            "win32"
        } else {
            std::env::consts::OS
        }
        .into(),
    };
    let decision = serde_json::to_value(crate::host_decision::decide_host_action(
        &client,
        host,
        crate::host_decision::HostDecisionPolicy::Upgrade,
    ))
    .expect("decision has no failing serializer");
    let lifecycle = host
        .and_then(|host| host.lifecycle)
        .map(|lifecycle| match lifecycle {
            crate::host_protocol_info::HostLifecycle::Ready => "ready",
            crate::host_protocol_info::HostLifecycle::Stopping => "stopping",
            crate::host_protocol_info::HostLifecycle::Unresponsive => "unresponsive",
        });
    let mut payload = serde_json::json!({"socket":socket,"pid":pid,"lifecycle":lifecycle,"instanceId":host.and_then(|host|host.instance_id.as_ref()),"generation":host.and_then(|host|host.generation),"engineVersion":host.and_then(|host|host.engine_version.as_ref()),"engineOrdinal":host.and_then(|host|host.engine_ordinal),"capabilities":host.map_or(&[][..],|host|host.capabilities.as_slice()),"launchProfileId":host.and_then(|host|host.launch_profile.as_ref()).map(|profile|&profile.profile_id),"upgradeable":decision["upgradeable"]});
    // omo b9a4f146d5 (#14375): an ensure that reused a host serving another runtime build names both
    // builds, so the daemon layer can hand the idle stale host over to the installed build.
    if let Some(host) = host {
        payload["runtimeBuildId"] = host
            .runtime_build_id
            .clone()
            .map(serde_json::Value::from)
            .unwrap_or(serde_json::Value::Null);
        payload["clientRuntimeBuildId"] = crate::runtime_build_id::client_runtime_build_id()
            .map_or_else(|| serde_json::Value::Null, serde_json::Value::from);
        payload["handover"] = host.handover.clone().unwrap_or(serde_json::Value::Null);
    }
    payload
}
/// A runtime build id as a line shows it: `sha256:` and the first 12 hex digits (omo b9a4f146d5).
pub fn short_build(id: &str) -> String {
    let trimmed = id.strip_prefix("sha256:").unwrap_or(id);
    let hex_prefix: String = trimmed.chars().take(12).collect();
    format!("sha256:{hex_prefix}")
}

/// The stale-install detail of a busy host holding an idle handover to the installed build
/// (`handover_pending` / `handover_switching` / `handover_blocked`), or `None`.
fn sanitize_reason(raw: Option<&str>) -> String {
    let token: String = raw
        .unwrap_or("unknown")
        .chars()
        .filter(|char| char.is_ascii_alphanumeric() || matches!(char, '_' | '-' | '.'))
        .take(64)
        .collect();
    if token.is_empty() {
        "unknown".to_owned()
    } else {
        token
    }
}

pub fn stale_install_detail(handover: &serde_json::Value) -> Option<String> {
    let target_value = handover
        .get("targetRuntimeBuildId")
        .or_else(|| handover.get("target_runtime_build_id"))?;
    let target = crate::runtime_build_id::parse_runtime_build_id(target_value)?;
    match handover.get("state").and_then(serde_json::Value::as_str) {
        Some("handover_pending") | Some("handover_switching") => Some(format!(
            "stale install: hands over to {} when idle",
            short_build(target)
        )),
        Some("handover_blocked") => Some(format!(
            "stale install: handover blocked ({})",
            sanitize_reason(handover.get("reason").and_then(serde_json::Value::as_str))
        )),
        _ => None,
    }
}

pub async fn status_outcome(
    socket: &str,
    agent_dir: &std::path::Path,
    include_workers: bool,
) -> std::io::Result<HostOutcome> {
    let payload = crate::host_status::read_host_status(socket, agent_dir, include_workers).await?;
    Ok(HostOutcome {
        exit_code: if payload["reachable"] == true {
            HOST_EXIT_OK
        } else {
            HOST_EXIT_REFUSED
        },
        payload,
    })
}
/// `status --all`, with the exit vocabulary of one socket: 0 while anything answers, 3 when nothing does (or nothing
/// is there). The rows are `{ endpoints }` (senpi `statusAllOutcome`).
pub async fn status_all_outcome(
    agent_dir: &std::path::Path,
    include_workers: bool,
) -> std::io::Result<HostOutcome> {
    let rows =
        crate::host_status_all::read_all_host_status(agent_dir, include_workers, None).await?;
    Ok(status_all_payload(rows))
}
fn status_all_payload(endpoints: Vec<serde_json::Value>) -> HostOutcome {
    let reachable = endpoints
        .iter()
        .any(|endpoint| endpoint["reachable"] == true);
    HostOutcome {
        exit_code: if reachable {
            HOST_EXIT_OK
        } else {
            HOST_EXIT_REFUSED
        },
        payload: serde_json::json!({ "endpoints": endpoints }),
    }
}
pub fn shard_path_outcome(
    kind: crate::host_endpoints::ShardKind,
    owner: &str,
    root: &std::path::Path,
) -> HostOutcome {
    let key = crate::host_endpoints::shard_key(kind, owner);
    HostOutcome {
        exit_code: HOST_EXIT_OK,
        payload: serde_json::json!({"kind":kind.as_str(),"key":key,"socket":crate::host_endpoints::shard_socket_path_for_key(root,kind,&key)}),
    }
}
pub async fn stop_outcome(
    socket: &str,
    agent_dir: &std::path::Path,
    drain: bool,
    force: bool,
) -> std::io::Result<HostOutcome> {
    stop_outcome_with(
        socket,
        agent_dir,
        StopOptions {
            drain,
            force,
            ..Default::default()
        },
    )
    .await
}
#[derive(Default)]
pub struct StopOptions {
    pub drain: bool,
    pub if_idle: bool,
    pub force: bool,
    pub immediate: bool,
    pub expected_generation: Option<HostStopGeneration>,
    pub instance_id: Option<String>,
    pub wait_ms: Option<u64>,
    /// Every live generation of the endpoint (senpi#8511); never with `drain` or `expected_generation`.
    pub all: bool,
}
/// `stop --all` (senpi#8511): every proven generation is signalled and named. A generation left running because its
/// identity could not be proven makes the answer a refusal, so a caller never reads "done" while one is still alive.
async fn stop_all_outcome(
    socket: &str,
    agent_dir: &std::path::Path,
    force: bool,
    immediate: bool,
) -> std::io::Result<HostOutcome> {
    let outcome = crate::host_stop::stop_all_hosts(crate::host_stop::StopHostOptions {
        socket: socket.into(),
        agent_dir: Some(agent_dir.into()),
        force,
        immediate,
        ..Default::default()
    })
    .await?;
    let result = match outcome {
        crate::host_stop::StopAllHostsOutcome::Refuse { reason } => {
            return Ok(refusal(
                false,
                None,
                serde_json::Map::from_iter([
                    ("reason".into(), reason.into()),
                    ("socket".into(), socket.into()),
                ]),
            ));
        }
        crate::host_stop::StopAllHostsOutcome::StoppedAll(result) => result,
    };
    let unproven = !result.unproven.is_empty();
    let mut payload: serde_json::Map<String, serde_json::Value> = serde_json::Map::from_iter([
        ("action".into(), "stopped_all".into()),
        ("stopped".into(), serde_json::to_value(result.stopped)?),
        ("unproven".into(), serde_json::to_value(result.unproven)?),
        ("socket".into(), socket.into()),
    ]);
    if !unproven {
        return Ok(HostOutcome {
            exit_code: HOST_EXIT_OK,
            payload: payload.into(),
        });
    }
    // senpi `refusal("refuse", undefined, { ...payload, reason })`: the body's `action` stays `stopped_all`.
    payload.insert("reason".into(), "unknown_owner".into());
    Ok(refusal(false, None, payload))
}
pub async fn stop_outcome_with(
    socket: &str,
    agent_dir: &std::path::Path,
    options: StopOptions,
) -> std::io::Result<HostOutcome> {
    let StopOptions {
        drain,
        if_idle,
        force,
        immediate,
        expected_generation,
        instance_id,
        wait_ms,
        all,
    } = options;
    // `immediate` is a hard stop, never a drain (senpi#7811): refused here too, not only in the CLI parser, so a
    // caller that skips the parser cannot drain an owner's stop into a stall wait.
    if immediate && drain {
        return Ok(refusal(
            false,
            None,
            serde_json::Map::from_iter([
                ("reason".into(), "invalid_argument".into()),
                ("socket".into(), socket.into()),
                (
                    "detail".into(),
                    "immediate is for a hard stop, not drain".into(),
                ),
            ]),
        ));
    }
    if all && (drain || expected_generation.is_some() || instance_id.is_some() || wait_ms.is_some())
    {
        return Ok(refusal(
            false,
            None,
            serde_json::Map::from_iter([
                ("reason".into(), "invalid_argument".into()),
                ("socket".into(), socket.into()),
                (
                    "detail".into(),
                    "all stops every generation; it takes neither drain nor expected_generation"
                        .into(),
                ),
            ]),
        ));
    }
    // `if_idle` is a conditional DRAIN of a named generation: refused here too, not only in the CLI parser, so a caller
    // that skips the parser cannot reach the hard-stop path with it and have that stop reported as a refusal.
    if if_idle && (!drain || instance_id.is_none()) {
        return Ok(refusal(
            false,
            None,
            serde_json::Map::from_iter([
                ("reason".into(), "invalid_argument".into()),
                ("socket".into(), socket.into()),
                (
                    "detail".into(),
                    "if_idle requires drain and an instance id".into(),
                ),
            ]),
        ));
    }
    if all {
        return stop_all_outcome(socket, agent_dir, force, immediate).await;
    }
    if let Some(expected) = &expected_generation
        && let Some(reason) = stale_stop_generation(socket, agent_dir, expected)?
    {
        return Ok(refusal(
            false,
            None,
            serde_json::Map::from_iter([
                ("reason".into(), reason.into()),
                ("socket".into(), socket.into()),
            ]),
        ));
    }
    // A conditional drain has no client census: only the host can decide and close admission atomically
    // (senpi#6819), so it is judged there, never from these reads.
    if if_idle {
        let outcome = crate::host_stop::stop_host_with(crate::host_stop::StopHostOptions {
            socket: socket.into(),
            agent_dir: Some(agent_dir.into()),
            drain,
            instance_id,
            wait_ms,
            if_idle,
            timeout_ms: Some(HOST_PROBE_TIMEOUT_MS),
            ..Default::default()
        })
        .await?;
        let (action, reason, pid, instance, exited) = match outcome {
            crate::host_stop::StopHostOutcome::Drain(
                crate::host_stop_drain::DrainHostResult::Drained {
                    pid,
                    instance_id,
                    exited,
                },
            ) => ("drained", None, Some(pid), instance_id, exited),
            crate::host_stop::StopHostOutcome::Drain(
                crate::host_stop_drain::DrainHostResult::Refuse { reason },
            ) => ("refuse", Some(reason), None, None, None),
            crate::host_stop::StopHostOutcome::Refuse { reason } => {
                ("refuse", Some(reason), None, None, None)
            }
            // The guard above makes a conditional drain a drain request, which never hard-stops the host.
            crate::host_stop::StopHostOutcome::Stopped { .. } => {
                return Err(std::io::Error::other(
                    "a conditional drain cannot end in a hard stop",
                ));
            }
        };
        let mut payload = serde_json::json!({"action": action, "socket": socket});
        if let Some(reason) = reason {
            payload["reason"] = reason.into();
        }
        if let Some(pid) = pid {
            payload["pid"] = pid.into();
        }
        if let Some(instance_id) = instance {
            payload["instanceId"] = instance_id.into();
        }
        if let Some(exited) = exited {
            payload["exited"] = exited.into();
        }
        return Ok(HostOutcome {
            exit_code: if action == "refuse" {
                HOST_EXIT_REFUSED
            } else {
                HOST_EXIT_OK
            },
            payload,
        });
    }
    let host = crate::host_probe::probe_protocol_info(socket, 10000).await;
    let sessions = crate::host_status::read_session_counts(socket, true).await;
    let reason = if !drain && !force && sessions.foreign_attached + sessions.foreign_retained > 0 {
        Some("sessions_live")
    } else {
        let outcome = crate::host_stop::stop_host_with(crate::host_stop::StopHostOptions {
            socket: socket.into(),
            agent_dir: Some(agent_dir.into()),
            drain,
            instance_id,
            wait_ms,
            if_idle,
            force,
            immediate,
            timeout_ms: Some(HOST_PROBE_TIMEOUT_MS),
            expected_generation: if drain { None } else { expected_generation },
            ..Default::default()
        })
        .await?;
        match outcome {
            crate::host_stop::StopHostOutcome::Refuse { reason }
            | crate::host_stop::StopHostOutcome::Drain(
                crate::host_stop_drain::DrainHostResult::Refuse { reason },
            ) => Some(reason),
            crate::host_stop::StopHostOutcome::Drain(
                crate::host_stop_drain::DrainHostResult::Drained {
                    pid,
                    instance_id,
                    exited,
                },
            ) => {
                let mut payload = serde_json::json!({"action":"drained","socket":socket,"pid":pid,"sessions":sessions});
                if let Some(instance_id) = instance_id {
                    payload["instanceId"] = instance_id.into();
                }
                if let Some(exited) = exited {
                    payload["exited"] = exited.into();
                }
                return Ok(HostOutcome {
                    exit_code: HOST_EXIT_OK,
                    payload,
                });
            }
            crate::host_stop::StopHostOutcome::Stopped { pid } => {
                return Ok(HostOutcome {
                    exit_code: HOST_EXIT_OK,
                    payload: serde_json::json!({"action":"stopped","socket":socket,"pid":pid,"sessions":sessions}),
                });
            }
        }
    };
    Ok(refusal(
        false,
        host.as_ref(),
        serde_json::Map::from_iter([
            ("reason".into(), reason.into()),
            ("socket".into(), socket.into()),
            (
                "sessions".into(),
                serde_json::to_value(sessions).map_err(std::io::Error::other)?,
            ),
        ]),
    ))
}
/// A start this ensure performed, whether fresh or a handoff replacement: name each completed phase on stderr as
/// it completes (senpi#7898) and hand the marks to the answer's `startup.phases` (senpi#7818).
fn started_startup(
    startup: Vec<crate::host_startup_timeline::StartupMark>,
) -> Vec<crate::host_startup_timeline::StartupMark> {
    for mark in &startup {
        crate::host_supervisor_log::write_stderr_line(
            &crate::host_startup_timeline::startup_mark_line(mark),
        );
    }
    startup
}

/// The `startup` object every ensure answer carries (senpi#7818): the steps the command itself took, and the
/// phases of a generation it started (none when it started nothing). Refusals and fallbacks carry it too, so the
/// ensure answer's schema does not depend on its verdict.
fn startup_answer<N: Fn() -> f64, W: FnMut(&str)>(
    timer: &crate::host_startup_timeline::StepTimer<N, W>,
    phases: &[crate::host_startup_timeline::StartupMark],
) -> serde_json::Value {
    serde_json::json!({
        "steps_ms": timer.steps_ms(),
        "phases": crate::host_startup_timeline::startup_phase_spans(phases),
    })
}

pub fn ensure_action(
    reused: bool,
    before: Option<&HostProtocolInfo>,
    after: Option<&HostProtocolInfo>,
) -> &'static str {
    if reused {
        "reuse"
    } else if before.is_some_and(|before| {
        before.instance_id.as_ref() != after.and_then(|after| after.instance_id.as_ref())
    }) {
        "handoff"
    } else {
        "start"
    }
}
pub fn upgrade_refusal(reason: &str) -> &str {
    if reason == "handoff_unsupported" {
        "upgrade_unsupported"
    } else {
        reason
    }
}
pub fn refusal(
    fallback: bool,
    host: Option<&HostProtocolInfo>,
    mut body: serde_json::Map<String, serde_json::Value>,
) -> HostOutcome {
    let kind = if fallback { "fallback" } else { "refuse" };
    let mut payload = serde_json::Map::new();
    payload.insert("action".into(), kind.into());
    payload.append(&mut body);
    payload.insert("host".into(), crate::host_status::host_summary(host));
    HostOutcome {
        exit_code: if fallback {
            HOST_EXIT_FALLBACK
        } else {
            HOST_EXIT_REFUSED
        },
        payload: payload.into(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn status_request_reports_an_absent_host_as_refused() {
        let temp = tempfile::tempdir().unwrap();
        let outcome = run_host_request(HostRequest::Status {
            target: HostTarget {
                socket: temp
                    .path()
                    .join("absent.sock")
                    .to_string_lossy()
                    .into_owned(),
                agent_dir: temp.path().to_path_buf(),
            },
            include_workers: false,
            all: false,
        })
        .await
        .unwrap();
        assert_eq!(outcome.exit_code, HOST_EXIT_REFUSED);
        assert_eq!(outcome.payload["reachable"], false);
        assert!(outcome.payload.get("action").is_none());
    }
    #[test]
    fn status_all_answers_endpoints_and_refuses_when_nothing_answers() {
        let none = status_all_payload(Vec::new());
        assert_eq!(none.exit_code, HOST_EXIT_REFUSED);
        assert_eq!(none.payload, serde_json::json!({"endpoints": []}));
        let one = status_all_payload(vec![
            serde_json::json!({"socket": "a", "reachable": false}),
            serde_json::json!({"socket": "b", "reachable": true}),
        ]);
        assert_eq!(one.exit_code, HOST_EXIT_OK);
        assert_eq!(one.payload["endpoints"].as_array().map(Vec::len), Some(2));
    }
    #[test]
    fn identity_payload_carries_runtime_build_ids_and_handover() {
        let build = format!("sha256:{}", "a".repeat(64));
        let host = crate::host_protocol_info::parse_host_protocol_info(&serde_json::json!({
            "serverVersion":"1","capabilities":[],"instanceId":"i","generation":3,
            "runtimeBuildId": build,
            "handover": {"state": "handover_pending", "targetRuntimeBuildId": "sha256:bbb"},
        }))
        .unwrap();
        let payload = identity_payload("s", 7, Some(&host));
        assert_eq!(payload["runtimeBuildId"], build);
        assert_eq!(payload["handover"]["state"], "handover_pending");
        // clientRuntimeBuildId is this process's own id (or null when unreadable): present as a key.
        assert!(
            payload
                .as_object()
                .is_some_and(|object| object.contains_key("clientRuntimeBuildId"))
        );
        let without = identity_payload("s", 7, None);
        assert!(without.get("runtimeBuildId").is_none());
    }
    #[test]
    fn identity_payload_names_the_host_lifecycle() {
        let runtime = format!("sha256:{}", "f".repeat(64));
        let host = crate::host_protocol_info::parse_host_protocol_info(
            &serde_json::json!({"serverVersion":"1","capabilities":[],"lifecycle":"stopping","instanceId":"i","runtimeBuildId":runtime}),
        )
        .unwrap();
        let payload = identity_payload("s", 7, Some(&host));
        assert_eq!(payload["lifecycle"], "stopping");
        assert_eq!(payload["instanceId"], "i");
        assert_eq!(payload["runtimeBuildId"], runtime);
        assert!(identity_payload("s", 7, None)["lifecycle"].is_null());
    }
    #[test]
    fn ensure_labels_distinguish_identity_replacement_from_start() {
        let mut before = crate::host_protocol_info::parse_host_protocol_info(
            &serde_json::json!({"serverVersion":"1","capabilities":[]}),
        )
        .unwrap();
        assert_eq!(ensure_action(false, None, None), "start");
        assert_eq!(ensure_action(false, Some(&before), None), "start");
        before.instance_id = Some("old".into());
        assert_eq!(ensure_action(false, Some(&before), None), "handoff");
        assert_eq!(ensure_action(true, Some(&before), None), "reuse");
        assert_eq!(ensure_action(false, Some(&before), Some(&before)), "start");
    }
    // senpi#7818/#7898 review: a started generation's phases reach the answer (and its stderr line) whether the
    // ensure started it fresh or handed off to it - the install_gone replacement is a start like any other.
    #[test]
    fn a_started_generation_reports_its_phases_in_the_answer() {
        use crate::host_startup_timeline::{
            PUBLIC_VERIFIED, StartupMark, startup_mark_line, startup_phase_spans,
        };
        let marks = vec![StartupMark {
            phase: PUBLIC_VERIFIED,
            at_ms: 1_250.0,
        }];
        let spans = startup_phase_spans(&marks);
        assert_eq!(
            spans,
            vec![crate::host_startup_timeline::StartupPhaseSpan {
                phase: PUBLIC_VERIFIED,
                at_ms: 1_250,
                took_ms: 1_250,
            }]
        );
        assert_eq!(
            startup_mark_line(&marks[0]),
            "senpi host ensure: startup phase public_verified done at 1250 ms"
        );
        // The collection both Started and HandedOff go through keeps the marks for the answer.
        assert_eq!(started_startup(marks.clone()), marks);
    }
    // senpi#7818 review: refusal and fallback answers carry the same `startup` object (steps taken, no phases), so
    // the ensure answer's schema does not depend on its verdict.
    #[tokio::test]
    async fn refusal_and_fallback_answers_carry_startup() {
        let timer = crate::host_startup_timeline::StepTimer::new(|| 0.0, |_: &str| {});
        let answer = startup_answer(&timer, &[]);
        assert_eq!(answer["steps_ms"], serde_json::json!({}));
        assert_eq!(answer["phases"], serde_json::json!([]));
    }
    #[test]
    fn stop_binding_compares_instance_generation_pid_and_start_time() {
        let registered = crate::host_daemon_registration::RegisteredHost {
            pid: 7,
            process_start_time: Some("t".into()),
            socket: None,
            instance_id: "i".into(),
            generation: 2.,
            writer: None,
        };
        let expected = HostStopGeneration {
            instance_id: "i".into(),
            generation: 2,
            pid: 7,
            process_start_time: Some("t".into()),
        };
        assert_eq!(
            compare_stop_generation(Some(&registered), &expected),
            StopGenerationMatch::Proven
        );
        assert_eq!(
            compare_stop_generation(None, &expected),
            StopGenerationMatch::Stale
        );
        assert_eq!(
            compare_stop_generation(
                Some(&registered),
                &HostStopGeneration {
                    pid: 8,
                    ..expected.clone()
                }
            ),
            StopGenerationMatch::Stale
        );
        assert_eq!(
            compare_stop_generation(
                Some(&registered),
                &HostStopGeneration {
                    process_start_time: Some("u".into()),
                    ..expected.clone()
                }
            ),
            StopGenerationMatch::Stale
        );
        assert_eq!(
            compare_stop_generation(
                Some(&registered),
                &HostStopGeneration {
                    process_start_time: None,
                    ..expected.clone()
                }
            ),
            StopGenerationMatch::Unprovable
        );
        assert_eq!(
            generation_refusal(StopGenerationMatch::Stale),
            Some("stale_generation")
        );
        assert_eq!(
            generation_refusal(StopGenerationMatch::Unprovable),
            Some("unknown_owner")
        );
        assert_eq!(generation_refusal(StopGenerationMatch::Proven), None);
    }
    #[tokio::test]
    async fn stale_expected_generation_refuses_before_probing() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("absent.sock");
        let outcome = stop_outcome_with(
            socket.to_str().unwrap(),
            temp.path(),
            StopOptions {
                expected_generation: Some(HostStopGeneration {
                    instance_id: "i".into(),
                    generation: 1,
                    pid: 7,
                    process_start_time: None,
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome.exit_code, HOST_EXIT_REFUSED);
        assert_eq!(outcome.payload["reason"], "stale_generation");
    }
    #[test]
    fn ensure_refusal_body_carries_the_holder() {
        let holder = crate::host_holder::HostHolder {
            pid: 4,
            instance_id: "i".into(),
            generation: 1,
            process_start_time: None,
            engine_version: None,
            launch_profile_id: None,
            writer_pid: None,
        };
        let plain = crate::host_decision::HostEnsureRefusedError::new(
            "/s",
            crate::host_decision::HostRefusalReason::ForeignWriter,
            None,
        );
        assert!(ensure_refusal_body("/s", &plain).get("holder").is_none());
        let body = ensure_refusal_body("/s", &plain.with_holder(holder));
        assert_eq!(body["holder"]["pid"], 4);
        assert_eq!(body["reason"], "foreign_writer");
    }
    #[test]
    fn refusal_preserves_body_and_exit_code() {
        let outcome = refusal(
            true,
            None,
            serde_json::Map::from_iter([("reason".into(), "missing".into())]),
        );
        assert_eq!(outcome.exit_code, 4);
        assert_eq!(outcome.payload["action"], "fallback");
        assert!(outcome.payload["host"].is_null());
        assert_eq!(
            upgrade_refusal("handoff_unsupported"),
            "upgrade_unsupported"
        );
        assert_eq!(upgrade_refusal("unknown_owner"), "unknown_owner");
    }
    /// An endpoint nothing answers on, with one registered generation: a real child process named with `start`, or with
    /// its own start time.
    #[cfg(unix)]
    fn registered_child(start: Option<&str>) -> (tempfile::TempDir, String, tokio::process::Child) {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp
            .path()
            .join("absent.sock")
            .to_string_lossy()
            .into_owned();
        let child = tokio::process::Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths(&socket, temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        crate::host_daemon_registration::write_host_registration(
            &paths,
            &crate::host_daemon_registration::HostRegistration {
                pid,
                process_start_time: start
                    .map(str::to_owned)
                    .or_else(|| crate::host_reservations::read_process_start_time(pid)),
                socket: socket.clone(),
                instance_id: "g1".into(),
                generation: 1.,
                launch_profile_id: String::new(),
                build: None,
            },
        )
        .unwrap();
        (temp, socket, child)
    }
    // senpi#8511: a generation that cannot be proven empty is stopped only by force, and the answer names it.
    #[cfg(unix)]
    #[tokio::test]
    async fn stop_all_refuses_an_unanswering_generation_until_forced() {
        use std::os::unix::process::ExitStatusExt;
        let (temp, socket, mut child) = registered_child(None);
        let pid = child.id().unwrap();
        let refused = stop_all_outcome(&socket, temp.path(), false, false)
            .await
            .unwrap();
        assert_eq!(refused.exit_code, HOST_EXIT_REFUSED);
        assert_eq!(refused.payload["reason"], "sessions_unknown");
        assert!(child.try_wait().unwrap().is_none(), "nothing was signalled");

        let stopped = stop_all_outcome(&socket, temp.path(), true, false)
            .await
            .unwrap();
        assert_eq!(stopped.exit_code, HOST_EXIT_OK, "{}", stopped.payload);
        assert_eq!(stopped.payload["action"], "stopped_all");
        assert_eq!(
            stopped.payload["stopped"],
            serde_json::json!([{"instanceId": "g1", "pid": pid, "current": true}])
        );
        assert_eq!(stopped.payload["unproven"], serde_json::json!([]));
        let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
            .await
            .expect("the generation ends")
            .unwrap();
        assert_eq!(
            status.signal(),
            Some(rustix::process::Signal::TERM.as_raw())
        );
    }
    // A generation left running makes the answer a refusal, so no caller reads "done" while one is still alive.
    #[cfg(unix)]
    #[tokio::test]
    async fn stop_all_answers_a_refusal_naming_a_generation_it_cannot_prove() {
        let (temp, socket, mut child) = registered_child(Some("not-this-process"));
        let outcome = stop_all_outcome(&socket, temp.path(), true, false)
            .await
            .unwrap();
        assert_eq!(outcome.exit_code, HOST_EXIT_REFUSED);
        assert_eq!(outcome.payload["action"], "stopped_all");
        assert_eq!(outcome.payload["reason"], "unknown_owner");
        assert_eq!(outcome.payload["stopped"], serde_json::json!([]));
        assert_eq!(outcome.payload["unproven"][0]["instanceId"], "g1");
        assert!(child.try_wait().unwrap().is_none(), "nothing was signalled");
    }
    // senpi#7811: the runner refuses immediate+drain before any probe, so the core contract holds without the CLI.
    #[tokio::test]
    async fn an_immediate_drain_is_refused_invalid_argument() {
        let temp = tempfile::tempdir().unwrap();
        let outcome = stop_outcome_with(
            temp.path().join("absent.sock").to_str().unwrap(),
            temp.path(),
            StopOptions {
                drain: true,
                immediate: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome.exit_code, HOST_EXIT_REFUSED);
        assert_eq!(outcome.payload["reason"], "invalid_argument");
        assert_eq!(
            outcome.payload["detail"],
            "immediate is for a hard stop, not drain"
        );
    }
}

#[cfg(test)]
mod stale_install_tests {
    use super::*;

    #[test]
    fn a_pending_handover_reads_as_hands_over_when_idle() {
        let handover = serde_json::json!({
            "state": "handover_pending",
            "targetRuntimeBuildId": format!("sha256:{}", "b".repeat(64)),
        });
        assert_eq!(
            stale_install_detail(&handover).as_deref(),
            Some("stale install: hands over to sha256:bbbbbbbbbbbb when idle")
        );
    }

    #[test]
    fn a_blocked_handover_names_its_reason() {
        let handover = serde_json::json!({
            "state": "handover_blocked",
            "targetRuntimeBuildId": format!("sha256:{}", "b".repeat(64)),
            "reason": "idle_wait_expired",
        });
        assert_eq!(
            stale_install_detail(&handover).as_deref(),
            Some("stale install: handover blocked (idle_wait_expired)")
        );
    }

    #[test]
    fn short_build_never_slices_mid_character() {
        // 11 ascii bytes then a multibyte char straddling byte 12: must not panic.
        let id = format!("sha256:{}éééééééé", "a".repeat(11));
        let shown = short_build(&id);
        assert!(shown.starts_with("sha256:"));
        assert_eq!(shown.chars().count(), "sha256:".len() + 12);
    }

    #[test]
    fn an_invalid_target_names_nothing() {
        let handover = serde_json::json!({
            "state": "handover_pending",
            "targetRuntimeBuildId": "not-a-build-id with spaces\nand\ttabs",
        });
        assert_eq!(stale_install_detail(&handover), None);
    }

    #[test]
    fn a_blocked_reason_is_sanitized_to_a_token() {
        let handover = serde_json::json!({
            "state": "handover_blocked",
            "targetRuntimeBuildId": format!("sha256:{}", "b".repeat(64)),
            "reason": "bad\nreason with spaces and a very long tail tail tail tail tail tail tail",
        });
        let detail = stale_install_detail(&handover).expect("detail");
        let prefix = "stale install: handover blocked (";
        assert!(detail.starts_with(prefix), "{detail}");
        assert!(detail.ends_with(')'), "{detail}");
        let token = &detail[prefix.len()..detail.len() - 1];
        assert!(!token.contains('\n'), "{detail}");
        assert!(
            token
                .chars()
                .all(|char| char.is_ascii_alphanumeric() || matches!(char, '_' | '-' | '.')),
            "{detail}"
        );
        assert!(token.len() <= 64, "{detail}");
    }

    #[test]
    fn an_unrelated_handover_state_names_nothing() {
        let handover = serde_json::json!({
            "state": "handover_completed",
            "targetRuntimeBuildId": format!("sha256:{}", "b".repeat(64)),
        });
        assert_eq!(stale_install_detail(&handover), None);
        assert_eq!(stale_install_detail(&serde_json::json!({})), None);
    }
}
