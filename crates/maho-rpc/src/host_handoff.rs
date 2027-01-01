use crate::host_protocol_info::HostProtocolInfo;
#[derive(Debug, PartialEq, Eq)]
pub struct HandoffRefusal {
    pub reason: &'static str,
    pub upgradeable: bool,
    pub detail: Option<String>,
}
/// What a successor launch acts on: the endpoint, the running host, and the predecessor's proven identity -
/// `None` when nothing proves it, and then it is never signalled (senpi `startSuccessor` context).
pub struct HandoffContext {
    pub paths: crate::host_daemon_paths::HostDaemonPaths,
    pub host: HostProtocolInfo,
    pub owner: Option<crate::host_daemon_registration::RegisteredHost>,
}
const HANDOFF_PROBE_TIMEOUT_MS: u64 = 10_000;
/// The longest a handoff holds the ensure lock: its probe of the running host, the two session counts an
/// unregistered host gets (before the swap and the recount after it), then the successor's start.
pub const HANDOFF_LOCK_HOLD_MS: u64 = HANDOFF_PROBE_TIMEOUT_MS
    + 2 * crate::host_handoff_unregistered::SESSION_COUNT_TIMEOUT_MS
    + crate::host_successor::SUCCESSOR_START_BUDGET_MS;
/// One handoff request. `launch` is how the successor is launched from supervisor argv: `None` is THIS process's
/// runtime; a running host performing an idle handover passes the runtime of the CLI that asked for it (its
/// `command` and leading `args`, the supervisor argv appended).
/// `env` is the successor's environment overrides (`None` removes an inherited name; only daemon-allowed names
/// apply). `expected_runtime_build_id` is the runtime the successor must compute: set on its environment last,
/// never inherited by later daemons.
pub struct HandoffOptions {
    pub host_args: Vec<String>,
    pub policy: Option<crate::host_lifecycle::HostLifecyclePolicy>,
    pub env: std::collections::HashMap<String, Option<String>>,
    pub expected_runtime_build_id: Option<String>,
    pub launch_profile_id: String,
    pub readiness_ms: u64,
    pub launch: Option<crate::host_launch::HostLaunch>,
    /// The operator's explicit consent to hand a newer host down to an older (or unorderable) engine (senpi#7018).
    /// Only an operator command sets it (`host handoff --allow-downgrade`); it writes that consent into the running
    /// generation's directory for the host to check (senpi#7044).
    pub allow_downgrade: bool,
}
pub async fn handoff_host(
    socket: &str,
    agent_dir: &std::path::Path,
    options: HandoffOptions,
) -> std::io::Result<Result<crate::host_successor::RunningSuccessor, HandoffRefusal>> {
    let socket = crate::host_ensure::normalize_socket_path(socket);
    let paths = crate::host_daemon_paths::create_host_daemon_paths(socket, agent_dir);
    crate::host_daemon_paths::create_daemon_directories(&paths).map_err(|error| error.source)?;
    let mut lock = crate::ownership_safe_lock::acquire_ownership_safe_lock(
        &paths.lock_file,
        Default::default(),
    )
    .await
    .map_err(std::io::Error::other)?;
    let result = handoff_host_locked(socket, agent_dir, options).await;
    lock.release().map_err(std::io::Error::other)?;
    result
}
/// The handoff itself, for a caller that already holds this socket's ensure lock: an ensure's upgrade (senpi
/// `handoffHostLocked`). A host no registration proves goes through `handoff_unregistered_host`.
pub async fn handoff_host_locked(
    socket: &str,
    agent_dir: &std::path::Path,
    options: HandoffOptions,
) -> std::io::Result<Result<crate::host_successor::RunningSuccessor, HandoffRefusal>> {
    let socket = crate::host_ensure::normalize_socket_path(socket);
    let context = match prepare_handoff(
        socket,
        agent_dir,
        if cfg!(windows) {
            "win32"
        } else {
            std::env::consts::OS
        },
    )
    .await?
    {
        Ok(context) => context,
        Err(refusal) => return Ok(Err(refusal)),
    };
    // The engine of the binary this handoff will spawn, as that binary reports it (senpi#7044); unknown when it
    // cannot.
    let successor_engine = crate::host_successor_engine::read_successor_engine(
        crate::host_successor::successor_launch(&options),
        &options.env,
    )
    .await;
    if let Some(downgrade) = downgrade_refusal(&options, &context.host, successor_engine.as_ref()) {
        return Ok(Err(downgrade));
    }
    // The running host's own grant, asked last so it judges only a handoff this requester would make (senpi#7044).
    let mut admitted = if crate::host_decision::handoff_support(&context.host.capabilities)
        == Some(crate::host_decision::HandoffSupport::Admitted)
    {
        match host_admission(
            socket,
            &options,
            &context.host,
            successor_engine.as_ref(),
            &context.paths,
        )
        .await
        {
            HostAdmission::Granted(grant) => grant,
            HostAdmission::Refused(refusal) => return Ok(Err(refusal)),
        }
    } else {
        None
    };
    let result = if context.owner.is_none() {
        crate::host_handoff_unregistered::handoff_unregistered_host(
            socket,
            agent_dir,
            options,
            context,
            admitted.as_mut(),
        )
        .await
    } else {
        launch_successor(
            socket,
            agent_dir,
            options,
            &context,
            None,
            admitted.as_mut(),
        )
        .await
    };
    if let Some(admission) = admitted.as_mut() {
        admission.close();
    }
    result
}
/// Why the successor this handoff would spawn is refused: strictly older than the running host by the engine it
/// reports, unorderable against it, or unreported (senpi#7018/#7040/#7044). `allow_downgrade` is the caller's explicit
/// consent, and a host that advertises no ordinal is not judged.
fn downgrade_refusal(
    options: &HandoffOptions,
    host: &HostProtocolInfo,
    successor: Option<&maho_core::engine_build_identity::EngineBuildIdentity>,
) -> Option<HandoffRefusal> {
    if options.allow_downgrade {
        return None;
    }
    let ordinal = host.engine_ordinal?;
    let running = maho_core::engine_build_identity::engine_identity_of(
        host.engine_version.as_deref().unwrap_or_default(),
        ordinal,
    );
    let detail = match successor {
        None => format!(
            "the successor binary did not report its engine, so it cannot be ordered against the running host's {}",
            running.text
        ),
        Some(successor) => {
            maho_core::engine_build_identity::older_engine_detail(successor, &running)?
        }
    };
    Some(HandoffRefusal {
        reason: "older_engine",
        upgradeable: false,
        detail: Some(detail),
    })
}
/// What the running host made of this handoff: its grant (or `None` when it cannot be asked), or its refusal.
enum HostAdmission {
    Granted(Option<crate::host_handoff_admission_request::HeldAdmission>),
    Refused(HandoffRefusal),
}
/// The grant of a host that issues them, or its refusal as this handoff's result. A child its supervisor reports
/// `unresponsive` cannot be asked (the replacement oh-my-openagent#14659 needs): nothing is presented to it, and its
/// supervisor drains on its own once the successor takes the public socket (`host_supersession`).
async fn host_admission(
    socket: &str,
    options: &HandoffOptions,
    host: &HostProtocolInfo,
    successor_engine: Option<&maho_core::engine_build_identity::EngineBuildIdentity>,
    paths: &crate::host_daemon_paths::HostDaemonPaths,
) -> HostAdmission {
    if host.lifecycle == Some(crate::host_protocol_info::HostLifecycle::Unresponsive) {
        return HostAdmission::Granted(None);
    }
    let downgrade_consent = if options.allow_downgrade {
        host.instance_id.as_deref().and_then(|id| {
            if !crate::host_daemon_registration::is_generation_id(id) {
                return None;
            }
            crate::host_downgrade_consent::grant_downgrade_consent(
                &crate::host_daemon_paths::generation_paths(paths, id).dir,
            )
        })
    } else {
        None
    };
    let outcome = crate::host_handoff_admission_request::request_handoff_admission(
        socket,
        crate::host_handoff_admission_request::HandoffAdmissionTerms {
            successor_engine,
            downgrade_consent: downgrade_consent.as_deref(),
        },
        HANDOFF_PROBE_TIMEOUT_MS,
    )
    .await;
    match outcome {
        crate::host_handoff_admission_request::HandoffAdmissionOutcome::Admitted { admission } => {
            HostAdmission::Granted(Some(admission))
        }
        crate::host_handoff_admission_request::HandoffAdmissionOutcome::Refused {
            refused,
            detail,
        } => HostAdmission::Refused(HandoffRefusal {
            reason: refused,
            upgradeable: false,
            detail: Some(detail),
        }),
    }
}
/// Prepares and starts the successor generation for `context` (shared by the registered and unregistered paths).
pub async fn launch_successor(
    socket: &str,
    agent_dir: &std::path::Path,
    options: HandoffOptions,
    context: &HandoffContext,
    drain_gate: Option<crate::host_successor::DrainGate>,
    admission: Option<&mut crate::host_handoff_admission_request::HeldAdmission>,
) -> std::io::Result<Result<crate::host_successor::RunningSuccessor, HandoffRefusal>> {
    let generation = context
        .host
        .generation
        .map_or(0, |generation| generation as u64)
        + 1;
    let instance_id = crate::protocol_identity::resolve_instance_id(None);
    let boot_settings =
        crate::host_daemon_state::read_file_or_undefined(&context.paths.settings_file)?;
    let prepared = match crate::host_successor::prepare_successor(
        socket,
        &context.paths,
        generation,
        &instance_id,
        options.policy.as_ref(),
        &options.host_args,
    ) {
        Ok(prepared) => prepared,
        Err(crate::host_successor::PrepareSuccessorError::SocketPathTooLong(path)) => {
            return Ok(Err(HandoffRefusal {
                reason: "socket_path_too_long",
                upgradeable: true,
                detail: Some(path),
            }));
        }
        Err(crate::host_successor::PrepareSuccessorError::SocketReplaced) => {
            return Ok(Err(HandoffRefusal {
                reason: "socket_replaced",
                upgradeable: true,
                detail: None,
            }));
        }
        Err(error) => return Err(std::io::Error::other(error)),
    };
    let launch = match &options.launch {
        Some(base) => Ok(crate::host_launch::HostLaunch {
            command: base.command.clone(),
            args: base.args.iter().chain(&prepared.argv).cloned().collect(),
        }),
        None => crate::host_launch::default_host_launch(&prepared.argv),
    };
    let launch = match launch {
        Ok(launch) => launch,
        Err(error) => {
            restore_settings(&context.paths, boot_settings.as_deref());
            return Err(error);
        }
    };
    // senpi `startSuccessor`: the successor inherits the predecessor's lifetime owner (and its pipe when that owner is this process).
    let owner_pipe = match crate::host_lifecycle_activity::inherit_host_owner(
        context
            .host
            .instance_id
            .as_deref()
            .map(|id| crate::host_daemon_paths::generation_paths(&context.paths, id).dir)
            .as_deref(),
        &crate::host_daemon_paths::generation_paths(&context.paths, &instance_id).dir,
    ) {
        Ok(pipe) => pipe,
        Err(error) => {
            restore_settings(&context.paths, boot_settings.as_deref());
            return Err(error);
        }
    };
    let env = successor_launch_env(
        &maho_support::env_vars().collect(),
        agent_dir,
        &options,
        &context.paths,
        &instance_id,
        generation,
        if cfg!(windows) {
            "win32"
        } else {
            std::env::consts::OS
        },
    );
    crate::host_successor::start_successor_gated(
        context,
        socket,
        prepared.replaced,
        crate::host_successor::SuccessorLaunchOptions {
            launch,
            env,
            removed_env: crate::host_spawn_environment::removed_names(&options.env),
            instance_id,
            generation,
            launch_profile_id: crate::host_successor_profile::successor_launch_profile_id(&options),
            readiness_ms: options.readiness_ms,
            owner_pipe,
        },
        Some(boot_settings),
        drain_gate,
        admission,
    )
    .await
}
/// The successor's environment the senpi way (`successorHostEnvironment` -> `daemonEnvironment`): the allowlisted
/// process env, the caller's allowlisted overrides, then the generation's identity and the expected runtime build
/// forced LAST - an override naming an identity variable (an idle handover clears every name its host has) can
/// never strip the successor's instance id, generation or daemon dir.
pub fn successor_launch_env(
    process_env: &std::collections::BTreeMap<String, String>,
    agent_dir: &std::path::Path,
    options: &HandoffOptions,
    paths: &crate::host_daemon_paths::HostDaemonPaths,
    instance_id: &str,
    generation: u64,
    platform: &str,
) -> std::collections::HashMap<String, String> {
    let overrides: std::collections::BTreeMap<String, Option<String>> = options
        .env
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let agent_dir = agent_dir.to_string_lossy();
    crate::host_spawn_environment::successor_host_environment_from(
        process_env,
        &crate::host_spawn_environment::SuccessorHostEnvironment {
            agent_dir: Some(&*agent_dir),
            env: &overrides,
            expected_runtime_build_id: options.expected_runtime_build_id.as_deref(),
            paths,
            instance_id,
            generation,
        },
        platform,
    )
    .into_iter()
    .collect()
}
fn restore_settings(paths: &crate::host_daemon_paths::HostDaemonPaths, boot: Option<&str>) {
    let _ = match boot {
        Some(text) => std::fs::write(&paths.settings_file, text),
        None => std::fs::remove_file(&paths.settings_file),
    };
}
pub async fn prepare_handoff(
    socket: &str,
    agent_dir: &std::path::Path,
    platform: &str,
) -> std::io::Result<Result<HandoffContext, HandoffRefusal>> {
    if platform == "win32" {
        return Ok(Err(HandoffRefusal {
            reason: "upgrade_unsupported",
            upgradeable: false,
            detail: None,
        }));
    }
    let paths = crate::host_daemon_paths::create_host_daemon_paths(socket, agent_dir);
    // Created before the agent-dir guard on purpose: realpath needs the caller's dir to exist.
    crate::host_daemon_paths::create_daemon_directories(&paths).map_err(|error| error.source)?;
    // A host that answered but could not be proven is a typed refusal, never asked anything more (senpi#7568).
    let probed =
        crate::host_probe::probe_protocol_info_or_refusal(socket, HANDOFF_PROBE_TIMEOUT_MS).await;
    let probed = match probed {
        Ok(probed) => probed,
        Err(refusal) => {
            return Ok(Err(HandoffRefusal {
                reason: refusal.code,
                upgradeable: false,
                detail: Some(refusal.detail),
            }));
        }
    };
    let Some(host) = probed else {
        return Ok(Err(HandoffRefusal {
            reason: "no_host",
            upgradeable: false,
            detail: None,
        }));
    };
    if let Some(refusal) = handoff_refusal(platform, Some(&host), true) {
        return Ok(Err(refusal));
    }
    // The running host belongs to another agent dir; only a client of that dir may replace it (#3560).
    if let Some(detail) =
        crate::host_handoff_agent_dir::foreign_agent_dir_refusal(socket, agent_dir, &host)
    {
        return Ok(Err(HandoffRefusal {
            reason: crate::host_handoff_agent_dir::FOREIGN_AGENT_DIR,
            upgradeable: false,
            detail: Some(detail),
        }));
    }
    // A pointer an earlier prune dropped is given back to the one proven live generation (senpi#1911).
    crate::host_pointer_election::elect_pointer(&paths, socket, true);
    let registered = crate::host_daemon_registration::read_host_registration(&paths)?;
    let owner = crate::host_daemon_registration::proven_owner(registered.as_ref(), socket).cloned();
    Ok(Ok(HandoffContext { paths, host, owner }))
}
pub fn handoff_refusal(
    platform: &str,
    host: Option<&HostProtocolInfo>,
    owner_proven: bool,
) -> Option<HandoffRefusal> {
    let reason = if platform == "win32" {
        Some(("upgrade_unsupported", false))
    } else if let Some(host) = host {
        if crate::host_decision::handoff_support(&host.capabilities).is_none() {
            Some(("handoff_unsupported", false))
        } else if !owner_proven {
            Some(("unknown_owner", true))
        } else {
            None
        }
    } else {
        Some(("no_host", false))
    };
    reason.map(|(reason, upgradeable)| HandoffRefusal {
        reason,
        upgradeable,
        detail: None,
    })
}
#[cfg(test)]
mod env_tests {
    use super::*;
    use crate::{
        custom_capability::RPC_CLIENT_CAPABILITIES_ENV,
        host_daemon_paths::HOST_DAEMON_DIR_ENV,
        host_idle_handover::EXPECTED_RUNTIME_BUILD_ID_ENV,
        protocol_identity::{HOST_GENERATION_ENV, HOST_INSTANCE_ID_ENV},
    };
    use std::collections::{BTreeMap, HashMap};
    /// An idle handover clears every name its host has (identity included) and applies the requester's env: the
    /// successor still gets its own instance id, generation and daemon dir, and the expected runtime build.
    #[test]
    fn successor_env_keeps_its_identity_when_overrides_clear_every_inherited_name() {
        let process = BTreeMap::from([
            (HOST_INSTANCE_ID_ENV.to_owned(), "parent".to_owned()),
            (HOST_GENERATION_ENV.to_owned(), "1".to_owned()),
            (HOST_DAEMON_DIR_ENV.to_owned(), "/parent".to_owned()),
            ("PATH".to_owned(), "/bin".to_owned()),
            ("HOME".to_owned(), "/home/host".to_owned()),
            ("SECRET".to_owned(), "x".to_owned()),
        ]);
        let mut env: HashMap<String, Option<String>> =
            process.keys().map(|name| (name.clone(), None)).collect();
        env.insert("PATH".into(), Some("/requester/bin".into()));
        env.insert(HOST_INSTANCE_ID_ENV.into(), Some("forged".into()));
        let options = HandoffOptions {
            host_args: vec![],
            policy: None,
            env,
            expected_runtime_build_id: Some("sha256:b".into()),
            launch_profile_id: String::new(),
            readiness_ms: 1,
            launch: None,
            allow_downgrade: false,
        };
        let paths = crate::host_daemon_paths::host_daemon_directory_paths(std::path::Path::new(
            "/agent/rpc-host-daemon/abc",
        ));
        let launched = successor_launch_env(
            &process,
            std::path::Path::new("/agent"),
            &options,
            &paths,
            "successor",
            2,
            "linux",
        );
        assert_eq!(launched[HOST_INSTANCE_ID_ENV], "successor");
        assert_eq!(launched[HOST_GENERATION_ENV], "2");
        assert_eq!(launched[HOST_DAEMON_DIR_ENV], "/agent/rpc-host-daemon/abc");
        assert_eq!(launched[EXPECTED_RUNTIME_BUILD_ID_ENV], "sha256:b");
        assert_eq!(
            launched[RPC_CLIENT_CAPABILITIES_ENV],
            "extension_events,custom_unsupported"
        );
        assert_eq!(launched[&maho_core::config::env_agent_dir_var()], "/agent");
        assert_eq!(launched["PATH"], "/requester/bin");
        assert!(!launched.contains_key("HOME") && !launched.contains_key("SECRET"));
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn platform_and_capability_refusals_precede_owner_check() {
        let mut host = crate::host_protocol_info::parse_host_protocol_info(
            &serde_json::json!({"protocolVersion":1,"serverVersion":"1","capabilities":[]}),
        )
        .unwrap();
        assert_eq!(
            handoff_refusal("win32", None, false).unwrap().reason,
            "upgrade_unsupported"
        );
        assert_eq!(
            handoff_refusal("linux", None, false).unwrap().reason,
            "no_host"
        );
        assert_eq!(
            handoff_refusal("linux", Some(&host), false).unwrap().reason,
            "handoff_unsupported"
        );
        host.capabilities
            .push(crate::host_decision::GENERATION_HANDOFF_CAPABILITY.into());
        assert_eq!(
            handoff_refusal("linux", Some(&host), false),
            Some(HandoffRefusal {
                reason: "unknown_owner",
                upgradeable: true,
                detail: None
            })
        );
        assert!(handoff_refusal("linux", Some(&host), true).is_none());
    }

    // senpi#7018/#7040/#7044: the requester refuses a successor it cannot prove is not older than the running host.
    #[test]
    fn a_downgrade_is_refused_unless_it_is_allowed_or_the_host_states_no_engine() {
        let engine = |day: i64| {
            maho_core::engine_build_identity::engine_identity_of(
                &format!("2026.12.{day}"),
                [2026.0, 12.0, day as f64, 0.0, 0.0],
            )
        };
        let options = |allow_downgrade| HandoffOptions {
            host_args: vec![],
            policy: None,
            env: Default::default(),
            expected_runtime_build_id: None,
            launch_profile_id: String::new(),
            readiness_ms: 1,
            launch: None,
            allow_downgrade,
        };
        let mut host = crate::host_protocol_info::parse_host_protocol_info(
            &serde_json::json!({"protocolVersion":1,"serverVersion":"1","capabilities":[],"engineVersion":"2026.12.20","engineOrdinal":[2026,12,20,0,0]}),
        )
        .unwrap();
        for (successor, refused) in [
            (Some(engine(19)), true),
            (None, true),
            (Some(engine(20)), false),
            (Some(engine(21)), false),
        ] {
            let refusal = downgrade_refusal(&options(false), &host, successor.as_ref());
            assert_eq!(
                refusal.map(|refusal| (refusal.reason, refusal.upgradeable)),
                refused.then_some(("older_engine", false)),
                "{successor:?}"
            );
            assert_eq!(
                downgrade_refusal(&options(true), &host, successor.as_ref()),
                None
            );
        }
        host.engine_ordinal = None;
        assert_eq!(
            downgrade_refusal(&options(false), &host, Some(&engine(19))),
            None
        );
    }
}
