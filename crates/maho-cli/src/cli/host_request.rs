//! Port of senpi `cli/host-command.ts` (`runHostCommand` -> `runHostRequest`): builds the
//! `maho_rpc::host_runner::HostRequest` for `mhc host ensure|status|stop|handoff` and performs it.
//!
//! The machine-first contract is the pinned one: exactly one JSON line on stdout, an exit code that
//! classifies the outcome (`0` ok, `1` failed, `2` usage/launch-spec, `3` refused, `4` fallback),
//! and diagnostics on stderr. The launch spec is a FILE PATH whose owner/mode make it trustworthy,
//! and the daemon environment is an allowlist of names, never this process's whole environment.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use maho_rpc::host_daemon_env::{daemon_env_keys, daemon_env_overrides};
use maho_rpc::host_daemon_paths::create_host_daemon_paths;
use maho_rpc::host_daemon_state::HostDaemonSettings;
use maho_rpc::host_decision::{
    HOST_PROTOCOL_VERSION, HostDecisionClient, HostDecisionPolicy, REQUIRED_HOST_CAPABILITIES,
};
use maho_rpc::host_ensure::{
    HostStartOptions, ensure_supervisor_args, host_child_argv, host_env,
    host_runs_without_extensions,
};
use maho_rpc::host_handoff::HandoffOptions;
use maho_rpc::host_launch::{PINNED_HOST_CLIENT_CAPABILITIES, default_host_launch};
use maho_rpc::host_launch_spec::{
    HostLaunchSpecError, ResolvedHostLaunchSpec, load_host_launch_spec,
};
use maho_rpc::host_lifecycle::{DEFAULT_HOST_IDLE_EXIT_MS, HostLifecyclePolicy};
use maho_rpc::host_runner::{
    EnsureRequest, HostOutcome, HostRequest, HostTarget, RunHostRequestOptions,
    run_host_request_with,
};
use maho_rpc::protocol_identity::{HOST_INSTANCE_ID_ENV, host_launch_profile, resolve_instance_id};

use super::host_command::{HostSubcommand, ParsedHostArgs};

pub const DEFAULT_READINESS_MS: u64 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCommandError {
    LaunchSpec { reason: String, detail: String },
    Host(String),
}

impl HostCommandError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::LaunchSpec { .. } => 2,
            Self::Host(_) => 1,
        }
    }

    pub fn payload(&self) -> serde_json::Value {
        match self {
            Self::LaunchSpec { reason, detail } => {
                serde_json::json!({ "action": "error", "reason": reason, "detail": detail })
            }
            Self::Host(detail) => {
                serde_json::json!({ "action": "error", "reason": "host_error", "detail": detail })
            }
        }
    }
}

fn platform() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else {
        std::env::consts::OS
    }
}

/// senpi `launchSpec(specPath)`: the trusted resolved spec, or the daemon defaults.
pub fn resolve_launch_spec(
    spec_path: Option<&str>,
) -> Result<ResolvedHostLaunchSpec, HostCommandError> {
    let spec = match spec_path {
        None => Ok(ResolvedHostLaunchSpec {
            host_args: Vec::new(),
            policy: Default::default(),
            env: BTreeMap::new(),
        }),
        Some(path) => load_host_launch_spec(Path::new(path), platform()).map_err(
            |error: HostLaunchSpecError| HostCommandError::LaunchSpec {
                reason: error.reason.to_owned(),
                detail: error.detail,
            },
        ),
    }?;
    validate_launch_extensions(&spec.host_args)?;
    Ok(spec)
}

fn validate_launch_extensions(host_args: &[String]) -> Result<(), HostCommandError> {
    let unported = host_args.iter().enumerate().find_map(|(index, arg)| {
        let path = match arg.strip_prefix("--extension=") {
            Some(path) => path,
            None if arg == "--extension" => host_args.get(index + 1)?.as_str(),
            None => return None,
        };
        (!super::user_extensions::is_native_extension_path(path)).then_some(path)
    });
    if let Some(path) = unported {
        return Err(HostCommandError::Host(format!(
            "launch spec extension {path} has no native port; mhc cannot load arbitrary JavaScript or TypeScript extensions"
        )));
    }
    Ok(())
}

fn decision_policy(policy: &str) -> HostDecisionPolicy {
    match policy {
        "fallback" => HostDecisionPolicy::Fallback,
        "never" => HostDecisionPolicy::Never,
        _ => HostDecisionPolicy::Upgrade,
    }
}

fn process_env() -> BTreeMap<String, Option<String>> {
    maho_support::env_vars()
        .map(|(name, value)| (name, Some(value)))
        .collect()
}

pub fn host_target(socket: &str, agent_dir: &Path) -> HostTarget {
    HostTarget {
        socket: socket.to_owned(),
        agent_dir: agent_dir.to_path_buf(),
    }
}

fn ensure_request(
    target: &HostTarget,
    spec: &ResolvedHostLaunchSpec,
    policy: HostDecisionPolicy,
) -> Result<EnsureRequest, HostCommandError> {
    let agent_dir_text = target.agent_dir.to_string_lossy().into_owned();
    let daemon_dir = create_host_daemon_paths(&target.socket, &target.agent_dir).dir;
    let instance_id = resolve_instance_id(std::env::var(HOST_INSTANCE_ID_ENV).ok().as_deref());
    let generation = 0u64;
    let build = maho_core::engine_build_identity::engine_build_identity().clone();
    // senpi host-ensure.ts:292 `hostLaunchProfile(hostChildArgv(hostArgs), process.cwd())`: the profile
    // describes the host child's argv, so its session runtime is resolved exactly as that host resolves it.
    let cwd = std::env::current_dir().map_err(|error| HostCommandError::Host(error.to_string()))?;
    let launch_profile =
        host_launch_profile(&host_child_argv(&spec.host_args), &cwd.to_string_lossy()).ok();
    let client = HostDecisionClient {
        protocol_version: HOST_PROTOCOL_VERSION,
        // senpi `ensureClient`: an explicit `--tool-runtime` in the host args is a requirement.
        required_capabilities: REQUIRED_HOST_CAPABILITIES
            .iter()
            .map(|value| (*value).into())
            .chain(maho_rpc::host_ensure_client::requested_tool_runtime(
                &spec.host_args,
            ))
            .collect(),
        identity: build,
        launch_profile: launch_profile.clone(),
        // senpi#8586: a launch spec with `core.no_extensions` runs its host without extension discovery, so a
        // discovering host on this socket is refused `profile_isolation_unmet` instead of attached to.
        requires_no_extensions: host_runs_without_extensions(&spec.host_args),
        started_by_us: false,
        platform: platform().into(),
    };
    let supervisor_args = ensure_supervisor_args(&target.socket, &agent_dir_text, &spec.host_args);
    let launch = default_host_launch(&supervisor_args)
        .map_err(|error| HostCommandError::Host(error.to_string()))?;
    let host_policy = HostLifecyclePolicy {
        cold_start: spec
            .policy
            .cold_start
            .clone()
            .unwrap_or_else(|| "transient".into()),
        idle_exit_ms: spec
            .policy
            .idle_exit_ms
            .unwrap_or(DEFAULT_HOST_IDLE_EXIT_MS),
    };
    let settings = HostDaemonSettings {
        socket: target.socket.clone(),
        capabilities: PINNED_HOST_CLIENT_CAPABILITIES
            .iter()
            .map(|value| (*value).into())
            .collect(),
        cold_start: host_policy.cold_start.clone(),
        idle_exit_ms: host_policy.idle_exit_ms,
        generation: generation as f64,
        instance_id: instance_id.clone(),
    };
    let overrides = daemon_env_overrides(&process_env(), &spec.env, platform());
    let env = host_env(
        maho_support::env_vars().collect(),
        &overrides
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect::<HashMap<_, _>>(),
        &agent_dir_text,
        &daemon_dir.to_string_lossy(),
        &instance_id,
        generation,
    );
    let launch_profile_id = launch_profile.map_or_else(String::new, |profile| profile.profile_id);
    let start = HostStartOptions {
        env,
        removed_env: maho_rpc::host_spawn_environment::removed_names(&overrides),
        settings,
        launch_profile_id: launch_profile_id.clone(),
        timeout: std::time::Duration::from_millis(DEFAULT_READINESS_MS),
        owner: false,
    };
    let handoff = HandoffOptions {
        host_args: supervisor_args,
        policy: Some(host_policy),
        env: overrides.into_iter().collect(),
        expected_runtime_build_id: None,
        launch_profile_id,
        readiness_ms: DEFAULT_READINESS_MS,
        launch: None,
        allow_downgrade: false,
    };
    let env_keys = daemon_env_keys(&process_env(), &spec.env, platform());
    Ok(EnsureRequest {
        client,
        policy,
        launch,
        start,
        handoff,
        env_keys,
    })
}

/// senpi `hostRequest(parsed)`: the one request this invocation performs.
pub fn build_host_request(
    parsed: &ParsedHostArgs,
    socket: &str,
    agent_dir: &Path,
) -> Result<HostRequest, HostCommandError> {
    let target = host_target(socket, agent_dir);
    match parsed.subcommand {
        HostSubcommand::Ensure => {
            let spec = resolve_launch_spec(parsed.spec_path.as_deref())?;
            let policy = decision_policy(&parsed.policy);
            let request = ensure_request(&target, &spec, policy)?;
            Ok(HostRequest::Ensure {
                target,
                request: Box::new(request),
            })
        }
        HostSubcommand::Status => Ok(HostRequest::Status {
            target,
            include_workers: parsed.include_workers,
            all: parsed.all,
        }),
        HostSubcommand::Stop => Ok(HostRequest::Stop {
            target,
            drain: parsed.drain,
            if_idle: parsed.if_idle,
            force: parsed.force,
            immediate: parsed.immediate,
            expected_generation: parsed.expected_generation.clone(),
            instance_id: parsed.instance_id.clone(),
            wait_ms: parsed.wait_ms,
            all: parsed.all,
        }),
        HostSubcommand::Handoff => {
            let spec = resolve_launch_spec(parsed.spec_path.as_deref())?;
            let host_policy = HostLifecyclePolicy {
                cold_start: spec
                    .policy
                    .cold_start
                    .clone()
                    .unwrap_or_else(|| "transient".into()),
                idle_exit_ms: spec
                    .policy
                    .idle_exit_ms
                    .unwrap_or(DEFAULT_HOST_IDLE_EXIT_MS),
            };
            let overrides = daemon_env_overrides(&process_env(), &spec.env, platform());
            let options = HandoffOptions {
                host_args: ensure_supervisor_args(
                    socket,
                    &agent_dir.to_string_lossy(),
                    &spec.host_args,
                ),
                policy: Some(host_policy),
                env: overrides.into_iter().collect(),
                expected_runtime_build_id: None,
                launch_profile_id: String::new(),
                readiness_ms: DEFAULT_READINESS_MS,
                launch: None,
                allow_downgrade: parsed.allow_downgrade,
            };
            let env_keys = daemon_env_keys(&process_env(), &spec.env, platform());
            let handover = parsed.handover.as_ref().map(|terms| {
                maho_rpc::host_handover_request::IdleHandoverTerms {
                    operation_id: terms.operation_id.clone(),
                    if_instance_id: terms.if_instance_id.clone(),
                    if_generation: terms.if_generation,
                    target_runtime_build_id: terms.target_runtime_build_id.clone(),
                }
            });
            // mhc has no runtime build id function yet: `None` makes an idle handoff refuse (target_build_mismatch).
            Ok(HostRequest::Handoff {
                target,
                options: Box::new(options),
                env_keys,
                handover,
                client_runtime_build_id: None,
            })
        }
        HostSubcommand::ShardPath => {
            let root = parsed.root.as_ref().map_or_else(
                || agent_dir.join("rpc").join("shards"),
                std::path::PathBuf::from,
            );
            let root = std::path::absolute(&root).unwrap_or(root);
            Ok(HostRequest::ShardPath {
                kind: parsed
                    .kind
                    .unwrap_or(maho_rpc::host_endpoints::ShardKind::P),
                owner: parsed.owner.clone().unwrap_or_default(),
                root,
            })
        }
        HostSubcommand::Gc => {
            let dir = parsed
                .agent_dir
                .as_ref()
                .map_or_else(|| agent_dir.to_path_buf(), std::path::PathBuf::from);
            Ok(HostRequest::Gc {
                agent_dir: std::path::absolute(&dir).unwrap_or(dir),
            })
        }
    }
}

/// senpi v2026.10.27-2 `runHostCommand`: `--rpc-key-root`, the `--mcp-presenter-fd 4` bootstrap stream and
/// `--mcp-presenter-enforcement` ride `runHostRequest(request, options)`. The descriptor is adopted here
/// (close-on-exec from now on) and closed when the request's one spawn consumed it or the request ends.
pub fn request_options(parsed: &ParsedHostArgs) -> RunHostRequestOptions {
    RunHostRequestOptions {
        key_root: parsed.key_root.as_ref().map(std::path::PathBuf::from),
        presenter_bootstrap: parsed.presenter_bootstrap_fd.and_then(|fd| {
            maho_rpc::mcp_presenter_bootstrap::presenter_bootstrap_stream(fd as i32)
        }),
        mcp_presenter_enforcement: parsed.mcp_presenter_enforcement,
    }
}

/// The future a host transport returns.
pub type TransportFuture = std::pin::Pin<
    Box<dyn std::future::Future<Output = std::io::Result<HostOutcome>> + Send + 'static>,
>;

/// A host RPC transport for `run_with`. Manual `FnMut` impls are unstable, so the seam is an
/// owned callable trait: `run()` supplies [`ProductionTransport`], tests supply their own
/// recording type. Called up to twice (ensure, then handover), hence `Clone`.
pub trait HostTransport: Clone {
    fn call_transport(
        &mut self,
        request: HostRequest,
        options: RunHostRequestOptions,
    ) -> TransportFuture;
}

/// The production transport: a named `HostTransport`, so `run()` and the wiring tests exercise
/// the exact same code path. A closure wrapping `run_host_request_with` cannot satisfy the seam
/// (its internally captured future is tied to one concrete lifetime), hence the named struct.
#[derive(Clone, Default)]
pub struct ProductionTransport;

impl HostTransport for ProductionTransport {
    fn call_transport(
        &mut self,
        request: HostRequest,
        options: RunHostRequestOptions,
    ) -> TransportFuture {
        Box::pin(run_host_request_with(request, options))
    }
}

/// senpi `runHostCommand` body: perform the request and return its outcome.
pub async fn run(
    parsed: &ParsedHostArgs,
    socket: &str,
    agent_dir: &Path,
) -> Result<HostOutcome, HostCommandError> {
    run_with(parsed, socket, agent_dir, ProductionTransport).await
}

/// `run` with an injectable transport, for tests: the second (handover) RPC goes through the
/// same transport, and any failure there is reported on stderr without changing the ensure's
/// outcome or exit code. The transport is called up to twice (ensure, then handover), so it is a
/// [`HostTransport`] (which requires `Clone`).
pub async fn run_with<F>(
    parsed: &ParsedHostArgs,
    socket: &str,
    agent_dir: &Path,
    transport: F,
) -> Result<HostOutcome, HostCommandError>
where
    F: HostTransport,
{
    let mut transport = transport;
    let request = build_host_request(parsed, socket, agent_dir)?;
    let outcome = transport
        .call_transport(request, request_options(parsed))
        .await
        .map_err(|error| HostCommandError::Host(error.to_string()))?;
    // omo b9a4f146d5 (#14375): a reused stale host is asked to hand over when idle. The host
    // keeps serving either way, so a refused or failed handover is reported on stderr and the
    // ensure's outcome and exit code are preserved unchanged.
    if let Some(handover_request) = stale_handover_request(parsed, socket, agent_dir, &outcome) {
        match transport
            .clone()
            .call_transport(handover_request, request_options(parsed))
            .await
        {
            Ok(handover) if handover.exit_code == maho_rpc::host_runner::HOST_EXIT_OK => {}
            Ok(handover) => {
                eprintln!(
                    "host handover for the stale host was refused (exit {}): {}",
                    handover.exit_code,
                    handover.payload["reason"]
                        .as_str()
                        .unwrap_or(&handover.payload.to_string())
                );
            }
            Err(error) => {
                eprintln!("host handover for the stale host could not be asked: {error}");
            }
        }
    }
    Ok(outcome)
}

/// The idle-handover request a successful ensure outcome dictates, or `None` when the policy
/// forbids touching the host (`never`), the ensure did not succeed, or the reused host already
/// serves this build. Pure: the transport runs it, so policy/target/options are unit-testable.
fn stale_handover_request(
    parsed: &ParsedHostArgs,
    socket: &str,
    agent_dir: &Path,
    outcome: &HostOutcome,
) -> Option<HostRequest> {
    if parsed.subcommand != HostSubcommand::Ensure
        || outcome.exit_code != maho_rpc::host_runner::HOST_EXIT_OK
        || parsed.policy == "never"
    {
        return None;
    }
    let stale = stale_handover_terms(&outcome.payload)?;
    Some(HostRequest::Handoff {
        target: host_target(socket, agent_dir),
        options: Box::new(decoding_handoff_options(parsed, socket, agent_dir)),
        env_keys: Vec::new(),
        handover: Some(stale.terms),
        client_runtime_build_id: stale.client_build,
    })
}

fn decoding_handoff_options(
    parsed: &ParsedHostArgs,
    socket: &str,
    agent_dir: &Path,
) -> maho_rpc::host_handoff::HandoffOptions {
    let spec = resolve_launch_spec(parsed.spec_path.as_deref()).unwrap_or_default();
    let host_policy = maho_rpc::host_lifecycle::HostLifecyclePolicy {
        cold_start: spec
            .policy
            .cold_start
            .clone()
            .unwrap_or_else(|| "transient".to_owned()),
        idle_exit_ms: spec
            .policy
            .idle_exit_ms
            .unwrap_or(DEFAULT_HOST_IDLE_EXIT_MS),
    };
    maho_rpc::host_handoff::HandoffOptions {
        host_args: ensure_supervisor_args(socket, &agent_dir.to_string_lossy(), &spec.host_args),
        policy: Some(host_policy),
        env: daemon_env_overrides(&process_env(), &spec.env, platform())
            .into_iter()
            .collect(),
        expected_runtime_build_id: None,
        launch_profile_id: String::new(),
        readiness_ms: DEFAULT_READINESS_MS,
        launch: None,
        allow_downgrade: parsed.allow_downgrade,
    }
}

struct StaleHandover {
    terms: maho_rpc::host_handover_request::IdleHandoverTerms,
    client_build: Option<String>,
}

/// The idle-handover terms an ensure outcome naming a stale host dictates, or `None` when the
/// host already serves this build (or the outcome does not prove it).
fn stale_handover_terms(payload: &serde_json::Value) -> Option<StaleHandover> {
    if payload["action"].as_str() != Some("reuse") {
        return None;
    }
    let host_build = payload["runtimeBuildId"].as_str()?;
    let client_build = payload["clientRuntimeBuildId"].as_str()?;
    if host_build == client_build {
        return None;
    }
    // Only a host that advertises handover support (an object under `handover`) is asked; the
    // host-side `begin_handover` would refuse the rest anyway, and an empty instance cannot be named.
    if !payload["handover"].is_object() {
        return None;
    }
    let instance_id = payload["instanceId"].as_str().filter(|id| !id.is_empty())?;
    let generation_f64 = payload["generation"].as_f64()?;
    if generation_f64.fract() != 0.0 || generation_f64 < 0.0 {
        return None;
    }
    let generation = generation_f64 as u64;
    Some(StaleHandover {
        terms: maho_rpc::host_handover_request::IdleHandoverTerms {
            operation_id: uuid::Uuid::new_v4().to_string(),
            if_instance_id: instance_id.to_owned(),
            if_generation: generation,
            target_runtime_build_id: client_build.to_owned(),
        },
        client_build: Some(client_build.to_owned()),
    })
}

#[cfg(test)]
mod stale_handover_request_tests {
    use super::*;
    use crate::cli::host_command::parse_host_args;

    fn ensure_parsed(policy: &str) -> ParsedHostArgs {
        let mut parsed = parse_host_args(&["ensure".to_owned()]).expect("ensure args");
        parsed.policy = policy.to_owned();
        parsed
    }

    fn outcome(exit_code: i32, payload: serde_json::Value) -> HostOutcome {
        HostOutcome { exit_code, payload }
    }

    fn reuse(status: &str) -> serde_json::Value {
        serde_json::json!({
            "action": "reuse",
            "runtimeBuildId": "sha256:aaa",
            "clientRuntimeBuildId": "sha256:bbb",
            "instanceId": "inst-1",
            "generation": 3.0,
            "handover": {"state": status},
        })
    }

    #[test]
    fn successful_ensure_with_stale_host_builds_handoff_request() {
        let agent_dir = std::path::Path::new("/agent");
        let request = stale_handover_request(
            &ensure_parsed("upgrade"),
            "/agent/rpc/rpc.sock",
            agent_dir,
            &outcome(
                maho_rpc::host_runner::HOST_EXIT_OK,
                reuse("handover_pending"),
            ),
        )
        .expect("handoff request");
        match request {
            HostRequest::Handoff {
                target,
                options,
                env_keys,
                handover,
                client_runtime_build_id,
            } => {
                assert_eq!(target.socket, "/agent/rpc/rpc.sock");
                assert_eq!(target.agent_dir, agent_dir);
                assert!(env_keys.is_empty());
                let terms = handover.expect("terms");
                assert_eq!(terms.if_instance_id, "inst-1");
                assert_eq!(terms.if_generation, 3);
                assert_eq!(terms.target_runtime_build_id, "sha256:bbb");
                assert_eq!(client_runtime_build_id.as_deref(), Some("sha256:bbb"));
                assert!(options.expected_runtime_build_id.is_none());
                assert!(options.launch_profile_id.is_empty());
                assert!(options.launch.is_none());
                assert!(
                    options
                        .host_args
                        .iter()
                        .any(|arg| arg == "/agent/rpc/rpc.sock")
                );
            }
            _ => panic!("expected a Handoff request"),
        }
    }

    #[test]
    fn a_downgrade_consent_is_set_on_the_handoff_options_and_a_stale_retry() {
        let agent = std::path::Path::new("/agent");
        let mut parsed = ensure_parsed("upgrade");
        parsed.allow_downgrade = true;
        let stale = stale_handover_request(
            &parsed,
            "/s",
            agent,
            &outcome(
                maho_rpc::host_runner::HOST_EXIT_OK,
                reuse("handover_pending"),
            ),
        )
        .expect("stale request");
        match stale {
            HostRequest::Handoff { options, .. } => assert!(options.allow_downgrade),
            _ => panic!("handoff"),
        }
        let mut parsed = parse_host_args(&["handoff".to_owned()]).expect("handoff args");
        parsed.allow_downgrade = true;
        parsed.handover = Some(crate::cli::host_handover_args::IdleHandoverTerms {
            operation_id: "op".into(),
            if_instance_id: "inst".into(),
            if_generation: 1,
            target_runtime_build_id: "sha256:bbb".into(),
        });
        match build_host_request(&parsed, "/s", agent).expect("idle request") {
            HostRequest::Handoff {
                options, handover, ..
            } => {
                assert!(options.allow_downgrade);
                assert!(handover.is_some());
            }
            _ => panic!("handoff"),
        }
        parsed.allow_downgrade = false;
        match build_host_request(&parsed, "/s", agent).expect("idle request") {
            HostRequest::Handoff { options, .. } => assert!(!options.allow_downgrade),
            _ => panic!("handoff"),
        }
    }

    #[test]
    fn policy_never_suppresses_the_handoff() {
        let request = stale_handover_request(
            &ensure_parsed("never"),
            "/s",
            std::path::Path::new("/agent"),
            &outcome(
                maho_rpc::host_runner::HOST_EXIT_OK,
                reuse("handover_pending"),
            ),
        );
        assert!(request.is_none());
    }

    #[test]
    fn failed_ensure_suppresses_the_handoff_and_preserves_the_outcome() {
        let request = stale_handover_request(
            &ensure_parsed("upgrade"),
            "/s",
            std::path::Path::new("/agent"),
            &outcome(
                maho_rpc::host_runner::HOST_EXIT_REFUSED,
                reuse("handover_pending"),
            ),
        );
        assert!(
            request.is_none(),
            "a refused ensure must not ask for handover"
        );
    }

    #[test]
    fn same_build_suppresses_the_handoff() {
        let mut payload = reuse("handover_pending");
        payload["runtimeBuildId"] = serde_json::json!("sha256:bbb");
        let request = stale_handover_request(
            &ensure_parsed("upgrade"),
            "/s",
            std::path::Path::new("/agent"),
            &outcome(maho_rpc::host_runner::HOST_EXIT_OK, payload),
        );
        assert!(request.is_none());
    }
}

#[cfg(test)]
mod stale_handover_tests {
    use super::*;

    fn reuse_payload(
        host_build: &str,
        client_build: &str,
        extra: serde_json::Value,
    ) -> serde_json::Value {
        let mut payload = serde_json::json!({
            "action": "reuse",
            "runtimeBuildId": host_build,
            "clientRuntimeBuildId": client_build,
            "instanceId": "inst-1",
            "generation": 3.0,
            "handover": {"state": "handover_pending"},
        });
        for (key, value) in extra.as_object().cloned().unwrap_or_default() {
            payload[key] = value;
        }
        payload
    }

    #[test]
    fn reuse_with_build_mismatch_yields_terms_naming_the_client_build() {
        let payload = reuse_payload("sha256:aaa", "sha256:bbb", serde_json::json!({}));
        let stale = stale_handover_terms(&payload).expect("terms");
        assert_eq!(stale.terms.if_instance_id, "inst-1");
        assert_eq!(stale.terms.if_generation, 3);
        assert_eq!(stale.terms.target_runtime_build_id, "sha256:bbb");
        assert_eq!(stale.client_build.as_deref(), Some("sha256:bbb"));
        assert!(!stale.terms.operation_id.is_empty());
    }

    #[test]
    fn same_build_yields_no_terms() {
        let payload = reuse_payload("sha256:same", "sha256:same", serde_json::json!({}));
        assert!(stale_handover_terms(&payload).is_none());
    }

    #[test]
    fn missing_handover_object_yields_no_terms() {
        let payload = reuse_payload(
            "sha256:aaa",
            "sha256:bbb",
            serde_json::json!({"handover": null}),
        );
        assert!(stale_handover_terms(&payload).is_none());
    }

    #[test]
    fn empty_instance_yields_no_terms() {
        let payload = reuse_payload(
            "sha256:aaa",
            "sha256:bbb",
            serde_json::json!({"instanceId": ""}),
        );
        assert!(stale_handover_terms(&payload).is_none());
    }

    #[test]
    fn non_integer_or_negative_generation_yields_no_terms() {
        for generation in [serde_json::json!(2.5), serde_json::json!(-1.0)] {
            let payload = reuse_payload(
                "sha256:aaa",
                "sha256:bbb",
                serde_json::json!({"warning": generation}),
            );
            let mut payload = payload;
            payload["generation"] = generation.clone();
            assert!(stale_handover_terms(&payload).is_none(), "{generation}");
        }
    }

    #[test]
    fn non_reuse_action_yields_no_terms() {
        let payload = reuse_payload(
            "sha256:aaa",
            "sha256:bbb",
            serde_json::json!({"action": "start"}),
        );
        assert!(stale_handover_terms(&payload).is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_validation_does_not_depend_on_argument_pair_alignment() {
        let unported = ["--offline", "--extension", "arbitrary.ts"].map(str::to_owned);
        let native = ["--offline", "--extension", "pi-ast-grep.ts"].map(str::to_owned);
        let joined = ["--offline", "--extension=arbitrary.ts"].map(str::to_owned);
        let trailing = ["--extension"].map(str::to_owned);
        for args in [&unported[..], &joined[..]] {
            let error = validate_launch_extensions(args).unwrap_err();
            assert_eq!(error.payload()["reason"], "host_error");
        }
        assert!(validate_launch_extensions(&native).is_ok());
        assert!(validate_launch_extensions(&trailing).is_ok());
    }
}

#[cfg(test)]
mod run_handover_wiring_tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::cli::host_command::parse_host_args;
    use maho_rpc::host_runner::{HOST_EXIT_OK, HOST_EXIT_REFUSED, HostOutcome};

    fn reuse_payload() -> serde_json::Value {
        serde_json::json!({
            "action": "reuse",
            "runtimeBuildId": "sha256:aaa",
            "clientRuntimeBuildId": "sha256:bbb",
            "instanceId": "inst-1",
            "generation": 3.0,
            "handover": {"state": "handover_pending"},
        })
    }

    type RecordedCalls = Arc<Mutex<Vec<&'static str>>>;

    struct RecordedTransport {
        shared: Arc<(RecordedCalls, Mutex<Vec<std::io::Result<HostOutcome>>>)>,
    }

    impl Clone for RecordedTransport {
        fn clone(&self) -> Self {
            Self {
                shared: Arc::clone(&self.shared),
            }
        }
    }

    impl HostTransport for RecordedTransport {
        fn call_transport(
            &mut self,
            request: HostRequest,
            _options: RunHostRequestOptions,
        ) -> TransportFuture {
            let shared = Arc::clone(&self.shared);
            let pinned: TransportFuture = Box::pin(async move {
                let index = {
                    let mut calls_locked = shared.0.lock().expect("calls");
                    calls_locked.push(match request {
                        HostRequest::Ensure { .. } => "ensure",
                        HostRequest::Handoff { .. } => "handoff",
                        _ => "other",
                    });
                    calls_locked.len() - 1
                };
                shared
                    .1
                    .lock()
                    .expect("outcomes")
                    .get(index)
                    .map(|outcome| {
                        outcome.as_ref().map(|value| HostOutcome {
                            exit_code: value.exit_code,
                            payload: value.payload.clone(),
                        })
                    })
                    .unwrap_or_else(|| {
                        Ok(HostOutcome {
                            exit_code: HOST_EXIT_OK,
                            payload: serde_json::json!({}),
                        })
                    })
                    .map_err(|error| std::io::Error::new(error.kind(), error.to_string()))
            });
            pinned
        }
    }

    fn recording_transport(outcomes: Vec<std::io::Result<HostOutcome>>) -> RecordedTransport {
        let calls = Arc::new(Mutex::new(Vec::new()));
        RecordedTransport {
            shared: Arc::new((calls, Mutex::new(outcomes))),
        }
    }

    impl RecordedTransport {
        fn calls(&self) -> Vec<&'static str> {
            self.shared.0.lock().expect("calls").clone()
        }
    }

    fn parsed(args: &[&str]) -> ParsedHostArgs {
        parse_host_args(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
            .expect("args parse")
    }

    #[tokio::test]
    async fn a_stale_ensure_sends_one_handover_and_keeps_the_ensure_outcome() {
        let ensure = HostOutcome {
            exit_code: HOST_EXIT_OK,
            payload: reuse_payload(),
        };
        let recorded = recording_transport(vec![
            Ok(HostOutcome {
                exit_code: HOST_EXIT_OK,
                payload: ensure.payload.clone(),
            }),
            Ok(HostOutcome {
                exit_code: HOST_EXIT_OK,
                payload: serde_json::json!({"action": "handover_pending"}),
            }),
        ]);
        let outcome = run_with(
            &parsed(&["ensure"]),
            "/s.sock",
            std::path::Path::new("/agent"),
            recorded.clone(),
        )
        .await
        .expect("run");
        assert_eq!(outcome.exit_code, HOST_EXIT_OK);
        assert_eq!(outcome.payload, ensure.payload);
        assert_eq!(recorded.calls(), ["ensure", "handoff"]);
    }

    #[tokio::test]
    async fn a_failed_handover_preserves_the_ensure_outcome() {
        let ensure = HostOutcome {
            exit_code: HOST_EXIT_OK,
            payload: reuse_payload(),
        };
        let recorded = recording_transport(vec![
            Ok(HostOutcome {
                exit_code: HOST_EXIT_OK,
                payload: ensure.payload.clone(),
            }),
            Err(std::io::Error::other("handover transport down")),
        ]);
        let outcome = run_with(
            &parsed(&["ensure"]),
            "/s.sock",
            std::path::Path::new("/agent"),
            recorded.clone(),
        )
        .await
        .expect("run keeps the ensure outcome");
        assert_eq!(outcome.exit_code, HOST_EXIT_OK);
        assert_eq!(outcome.payload, ensure.payload);
        assert_eq!(recorded.calls(), ["ensure", "handoff"]);
    }

    #[tokio::test]
    async fn a_refused_handover_keeps_the_ensure_outcome() {
        let ensure = HostOutcome {
            exit_code: HOST_EXIT_OK,
            payload: reuse_payload(),
        };
        let recorded = recording_transport(vec![
            Ok(HostOutcome {
                exit_code: HOST_EXIT_OK,
                payload: ensure.payload.clone(),
            }),
            Ok(HostOutcome {
                exit_code: HOST_EXIT_REFUSED,
                payload: serde_json::json!({"reason": "handover_in_progress"}),
            }),
        ]);
        let outcome = run_with(
            &parsed(&["ensure"]),
            "/s.sock",
            std::path::Path::new("/agent"),
            recorded.clone(),
        )
        .await
        .expect("run keeps the ensure outcome");
        assert_eq!(outcome.exit_code, HOST_EXIT_OK);
        assert_eq!(outcome.payload, ensure.payload);
        assert_eq!(recorded.calls(), ["ensure", "handoff"]);
    }

    #[tokio::test]
    async fn never_status_and_failed_ensure_never_send_a_second_request() {
        for (args, exit_code) in [
            (&["ensure", "--policy", "never"][..], HOST_EXIT_OK),
            (&["ensure"][..], HOST_EXIT_REFUSED),
            (&["status"][..], HOST_EXIT_OK),
        ] {
            let ensure = HostOutcome {
                exit_code,
                payload: reuse_payload(),
            };
            let recorded = recording_transport(vec![Ok(HostOutcome {
                exit_code,
                payload: ensure.payload.clone(),
            })]);
            let outcome = run_with(
                &parsed(args),
                "/s.sock",
                std::path::Path::new("/agent"),
                recorded.clone(),
            )
            .await
            .expect("run");
            assert_eq!(outcome.exit_code, exit_code, "{args:?}");
            assert_eq!(
                recorded.calls(),
                [if args[0] == "status" {
                    "other"
                } else {
                    "ensure"
                }],
                "{args:?} must not send a second request"
            );
        }
    }
}
