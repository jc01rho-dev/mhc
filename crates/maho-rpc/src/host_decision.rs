use crate::host_holder::{HostHolder, describe_host_holder};
pub use crate::host_protocol_info::{
    HostLifecycle, HostProtocolInfo, RpcLaunchProfile, parse_host_protocol_info,
};
use maho_core::engine_build_identity::EngineBuildIdentity;
use serde::Serialize;

pub const HOST_PROTOCOL_VERSION: u32 = 1;
pub const GENERATION_HANDOFF_CAPABILITY: &str = "generation_handoff";
/// HOST capability (senpi#7044): this host can be handed off, and it grants every handoff itself: it drains only for
/// `drain_for_handoff` presenting the grant `admit_handoff` issued on the same connection
/// (`host_handoff_admission`), and ignores a bare SIGUSR1. It replaces `generation_handoff` on such a host, so a client
/// from before the admission, which acts only on that name, never hands it off.
pub const HANDOFF_ADMISSION_CAPABILITY: &str = "handoff_admission";

/// How a host can be handed off: `Admitted` asks it for a grant and presents it back, `Legacy` (a host from before the
/// admission) drains on SIGUSR1, and `None` is a host that cannot be handed off at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffSupport {
    Admitted,
    Legacy,
}

/// How a host can be handed off, by what it advertises (senpi `handoffSupport`).
pub fn handoff_support(capabilities: &[String]) -> Option<HandoffSupport> {
    if capabilities
        .iter()
        .any(|capability| capability == HANDOFF_ADMISSION_CAPABILITY)
    {
        return Some(HandoffSupport::Admitted);
    }
    capabilities
        .iter()
        .any(|capability| capability == GENERATION_HANDOFF_CAPABILITY)
        .then_some(HandoffSupport::Legacy)
}
pub const REQUIRED_HOST_CAPABILITIES: [&str; 4] = [
    "multi_session",
    "extension_events",
    "session_context",
    "session_kind",
];

#[derive(Clone)]
pub struct HostDecisionClient {
    pub protocol_version: u32,
    pub required_capabilities: Vec<String>,
    pub identity: EngineBuildIdentity,
    pub launch_profile: Option<RpcLaunchProfile>,
    /// senpi#8586: the client's host runs `--no-extensions`, so a running host that discovers extensions is refused
    /// `profile_isolation_unmet` instead of attached to.
    pub requires_no_extensions: bool,
    pub started_by_us: bool,
    pub platform: String,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostDecisionPolicy {
    Upgrade,
    Fallback,
    Never,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostDecisionWarning {
    ProfileNarrowerAttached,
    ProfileMismatchAttached,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum HostDecision {
    Start {
        reason: StartReason,
        upgradeable: bool,
    },
    Refuse {
        reason: RefuseReason,
        upgradeable: bool,
    },
    Fallback {
        reason: FallbackReason,
        upgradeable: bool,
    },
    Reuse {
        reason: ReuseReason,
        upgradeable: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        warning: Option<HostDecisionWarning>,
    },
    Handoff {
        reason: HandoffReason,
        upgradeable: bool,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StartReason {
    NoHost,
    RestartOwnHost,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RefuseReason {
    Protocol,
    Capability,
    HostStopping,
    /// Its supervisor answers `lifecycle: "unresponsive"` (oh-my-openagent#14659).
    #[serde(rename = "host_unresponsive")]
    HostUnresponsive,
    /// The running host discovers extensions and this client requires a host that does not (senpi#8586).
    #[serde(rename = "profile_isolation_unmet")]
    ProfileIsolationUnmet,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackReason {
    Capability,
    EngineMismatch,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReuseReason {
    Compatible,
    HandoffUnsupported,
    Win32AttachOnly,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffReason {
    NewerEngine,
    Profile,
    /// The host runs this client's engine from an install no longer on disk (senpi#7086).
    InstallGone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostRefusalReason {
    Protocol,
    Capability,
    ForeignWriter,
    LegacyHost,
    HostBusy,
    HostStopping,
    HostStalled,
    HostUnresponsive,
    /// The unresponsive generation recorded no launch profile, so its isolation is unknown (senpi#8586).
    LaunchProfileUnknown,
    ProfileIsolationUnmet,
}
impl HostRefusalReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Protocol => "protocol",
            Self::Capability => "capability",
            Self::ForeignWriter => "foreign_writer",
            Self::LegacyHost => "legacy_host",
            Self::HostBusy => "host_busy",
            Self::HostStopping => "host_stopping",
            Self::HostStalled => "host_stalled",
            Self::HostUnresponsive => "host_unresponsive",
            Self::LaunchProfileUnknown => "launch_profile_unknown",
            Self::ProfileIsolationUnmet => "profile_isolation_unmet",
        }
    }
}
#[derive(Debug, thiserror::Error)]
#[error("RPC socket {socket} refused: {} - {detail}{}", reason.as_str(), held_by(.holder))]
pub struct HostEnsureRefusedError {
    pub socket: String,
    pub reason: HostRefusalReason,
    detail: String,
    /// The generation in the way, when its registration names one (`foreign_writer`).
    pub holder: Option<Box<HostHolder>>,
}
fn held_by(holder: &Option<Box<HostHolder>>) -> String {
    holder.as_ref().map_or_else(String::new, |holder| {
        format!(" (held by {})", describe_host_holder(holder))
    })
}
impl HostEnsureRefusedError {
    pub fn new(socket: &str, reason: HostRefusalReason, host: Option<&HostProtocolInfo>) -> Self {
        let detail = match reason {
            HostRefusalReason::Protocol => format!("the running host speaks protocol version {}, this build speaks {HOST_PROTOCOL_VERSION}",host.map_or_else(|| "unknown".into(),|host| host.protocol_version.to_string())),
            HostRefusalReason::Capability => {
                let missing = REQUIRED_HOST_CAPABILITIES.iter().filter(|capability| !host.is_some_and(|host| host.capabilities.iter().any(|value| value == **capability))).map(|value| serde_json::Value::String((*value).into())).collect::<Vec<_>>();
                format!("the running host is missing {}; it owns the socket, so no second host is started",serde_json::Value::Array(missing))
            }
            HostRefusalReason::ForeignWriter => "another process registered the host on this socket; it accepts connections but did not answer as a host, and this one may not signal it - stop that host explicitly (host stop --force), then ensure again".into(),
            HostRefusalReason::LegacyHost => "a host from before the per-socket daemon directory is still running on this endpoint; it is never signalled, and no second host is started beside it".into(),
            HostRefusalReason::HostBusy => "its socket accepts connections but did not answer inside the probe budget: a live host under load, which is never ended to make room for a replacement".into(),
            HostRefusalReason::HostStopping => "this generation is stopping; wait for its exit before launching a successor".into(),
            HostRefusalReason::HostStalled => "nothing reaches its socket, but its process is alive and its own loop-lag watchdog measured a recent stall: a stalled host is still serving its sessions, so it is neither stopped nor replaced".into(),
            HostRefusalReason::HostUnresponsive => "its supervisor answers, but the host behind it stopped answering new connections; new work is refused there, and the turns it holds keep running until a successor takes the socket".into(),
            HostRefusalReason::LaunchProfileUnknown => "its supervisor answers that the host stopped answering, but it recorded no launch profile, so whether its sessions ran without extension discovery is unknown; it is not replaced - stop it explicitly and ensure again".into(),
            HostRefusalReason::ProfileIsolationUnmet => "this ensure asks for a host without extension discovery (core.no_extensions) and the running host discovers extensions; it is neither attached to nor replaced - hand it off, use another socket, or ask again without the flag".into(),
        };
        Self {
            socket: socket.into(),
            reason,
            detail,
            holder: None,
        }
    }
    /// Names the generation in the way; the message then ends with ` (held by <holder>)`.
    #[must_use]
    pub fn with_holder(mut self, holder: HostHolder) -> Self {
        self.holder = Some(Box::new(holder));
        self
    }
    /// The refusal wording, without the socket prefix or the holder clause.
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

/** Asked for by the field, or implied by a launch profile without discovery: a direct caller may pass either. */
fn requires_no_extensions(client: &HostDecisionClient) -> bool {
    client.requires_no_extensions
        || client
            .launch_profile
            .as_ref()
            .map(|profile| profile.core.no_extensions)
            .unwrap_or(false)
}

fn covers(candidate: Option<&RpcLaunchProfile>, running: Option<&RpcLaunchProfile>) -> bool {
    match (candidate, running) {
        (Some(candidate), Some(running)) => {
            // Isolation stays symmetric across handoff: an isolated host (core.no_extensions) is never
            // replaced by a discovering successor, nor vice versa.
            candidate.core.no_extensions == running.core.no_extensions
                && running
                    .core
                    .extensions
                    .iter()
                    .all(|extension| candidate.core.extensions.contains(extension))
        }
        _ => false,
    }
}
fn profile_warning(
    client: &HostDecisionClient,
    host: &HostProtocolInfo,
) -> Option<HostDecisionWarning> {
    let (Some(candidate), Some(running)) = (&client.launch_profile, &host.launch_profile) else {
        return Some(HostDecisionWarning::ProfileMismatchAttached);
    };
    if candidate.profile_id == running.profile_id {
        return None;
    }
    if loosens_isolation(Some(candidate), Some(running)) {
        return Some(HostDecisionWarning::ProfileMismatchAttached);
    }
    Some(if covers(Some(candidate), Some(running)) {
        HostDecisionWarning::ProfileMismatchAttached
    } else {
        HostDecisionWarning::ProfileNarrowerAttached
    })
}
/// The candidate would discover extensions the running host excludes.
fn loosens_isolation(
    candidate: Option<&RpcLaunchProfile>,
    running: Option<&RpcLaunchProfile>,
) -> bool {
    running.is_some_and(|running| running.core.no_extensions)
        && !candidate.is_some_and(|candidate| candidate.core.no_extensions)
}
/// Whether the running host reports that it runs without extension discovery.
fn runs_without_extensions(host: &HostProtocolInfo) -> bool {
    host.launch_profile
        .as_ref()
        .is_some_and(|profile| profile.core.no_extensions)
}
fn newer(client: &HostDecisionClient, host: &HostProtocolInfo) -> bool {
    let Some(ordinal) = host.engine_ordinal else {
        return false;
    };
    let running = maho_core::engine_build_identity::engine_identity_of(
        host.engine_version.as_deref().unwrap_or_default(),
        ordinal,
    );
    maho_core::engine_build_identity::compare_engine_ordinal(&client.identity, &running) > 0
}
fn same_release(client: &HostDecisionClient, host: &HostProtocolInfo) -> bool {
    host.engine_ordinal.is_some_and(|ordinal| {
        client
            .identity
            .ordinal
            .iter()
            .take(4)
            .zip(ordinal.iter())
            .all(|(a, b)| {
                serde_json::Number::from(*a)
                    .as_f64()
                    .is_some_and(|a| a.total_cmp(b).is_eq())
            })
    })
}
pub fn decide_host_action(
    client: &HostDecisionClient,
    host: Option<&HostProtocolInfo>,
    policy: HostDecisionPolicy,
) -> HostDecision {
    let Some(host) = host else {
        return HostDecision::Start {
            reason: if client.started_by_us {
                StartReason::RestartOwnHost
            } else {
                StartReason::NoHost
            },
            upgradeable: false,
        };
    };
    if host.lifecycle == Some(HostLifecycle::Stopping) {
        return HostDecision::Refuse {
            reason: RefuseReason::HostStopping,
            upgradeable: false,
        };
    }
    // Never attached to: it refuses every request a new client sends (oh-my-openagent#14659).
    if host.lifecycle == Some(HostLifecycle::Unresponsive) {
        return HostDecision::Refuse {
            reason: RefuseReason::HostUnresponsive,
            upgradeable: false,
        };
    }
    if host
        .protocol_version
        .total_cmp(&f64::from(client.protocol_version))
        .is_ne()
    {
        return HostDecision::Refuse {
            reason: RefuseReason::Protocol,
            upgradeable: false,
        };
    }
    // senpi#8586: an ensure that runs its host `--no-extensions` refuses a running host that discovers extensions
    // instead of attaching to it; nothing is started beside the host that owns the socket.
    if requires_no_extensions(client) && !runs_without_extensions(host) {
        return HostDecision::Refuse {
            reason: RefuseReason::ProfileIsolationUnmet,
            upgradeable: false,
        };
    }
    if !client
        .required_capabilities
        .iter()
        .all(|capability| host.capabilities.contains(capability))
    {
        return if policy == HostDecisionPolicy::Fallback {
            HostDecision::Fallback {
                reason: FallbackReason::Capability,
                upgradeable: false,
            }
        } else {
            HostDecision::Refuse {
                reason: RefuseReason::Capability,
                upgradeable: false,
            }
        };
    }
    let upgradeable = client.platform != "win32" && handoff_support(&host.capabilities).is_some();
    if policy == HostDecisionPolicy::Fallback
        && host.engine_version.as_deref() != Some(&client.identity.text)
    {
        return HostDecision::Fallback {
            reason: FallbackReason::EngineMismatch,
            upgradeable,
        };
    }
    let warning = profile_warning(client, host);
    if client.platform == "win32" {
        return HostDecision::Reuse {
            reason: ReuseReason::Win32AttachOnly,
            upgradeable: false,
            warning,
        };
    }
    if !upgradeable {
        return HostDecision::Reuse {
            reason: ReuseReason::HandoffUnsupported,
            upgradeable: false,
            warning,
        };
    }
    if policy == HostDecisionPolicy::Upgrade
        && !loosens_isolation(client.launch_profile.as_ref(), host.launch_profile.as_ref())
        && newer(client, host)
        && covers(client.launch_profile.as_ref(), host.launch_profile.as_ref())
    {
        return HostDecision::Handoff {
            reason: if same_release(client, host) {
                HandoffReason::Profile
            } else {
                HandoffReason::NewerEngine
            },
            upgradeable: true,
        };
    }
    if policy == HostDecisionPolicy::Upgrade && replaces_gone_install(client, host) {
        return HostDecision::Handoff {
            reason: HandoffReason::InstallGone,
            upgradeable: true,
        };
    }
    HostDecision::Reuse {
        reason: ReuseReason::Compatible,
        upgradeable,
        warning,
    }
}
/// The same engine, serving from an install that is gone, and an extension set that covers the host's (senpi#7086).
fn replaces_gone_install(client: &HostDecisionClient, host: &HostProtocolInfo) -> bool {
    let Some(ordinal) = host.engine_ordinal else {
        return false;
    };
    if !crate::host_install::install_gone_replaces(host.install_present) {
        return false;
    }
    if loosens_isolation(client.launch_profile.as_ref(), host.launch_profile.as_ref()) {
        return false;
    }
    let running = maho_core::engine_build_identity::engine_identity_of(
        host.engine_version.as_deref().unwrap_or_default(),
        ordinal,
    );
    maho_core::engine_build_identity::comparable_engines(&client.identity, &running)
        && maho_core::engine_build_identity::compare_engine_ordinal(&client.identity, &running) == 0
        && covers(client.launch_profile.as_ref(), host.launch_profile.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_protocol_info::{RpcLaunchProfileCore, SessionRuntimeKind};
    use maho_core::engine_build_identity::{EngineBuildInput, engine_build_identity_from};
    fn profile(extensions: &[&str]) -> RpcLaunchProfile {
        RpcLaunchProfile {
            profile_id: extensions.join(","),
            core: RpcLaunchProfileCore {
                extensions: extensions.iter().map(|v| (*v).into()).collect(),
                multi_session: true,
                no_extensions: false,
                session_runtime: SessionRuntimeKind::InProcess,
            },
        }
    }
    fn client() -> HostDecisionClient {
        HostDecisionClient {
            protocol_version: 1,
            required_capabilities: REQUIRED_HOST_CAPABILITIES
                .iter()
                .map(|v| (*v).into())
                .collect(),
            identity: engine_build_identity_from(&EngineBuildInput {
                version: "2026.9.17".into(),
                ..Default::default()
            }),
            launch_profile: Some(profile(&["/plugin"])),
            requires_no_extensions: false,
            started_by_us: false,
            platform: "linux".into(),
        }
    }
    fn host() -> HostProtocolInfo {
        HostProtocolInfo {
            lifecycle: None,
            protocol_version: 1.0,
            server_version: "deliberately different".into(),
            capabilities: REQUIRED_HOST_CAPABILITIES
                .iter()
                .chain([GENERATION_HANDOFF_CAPABILITY].iter())
                .map(|v| (*v).into())
                .collect(),
            instance_id: None,
            connection_id: None,
            generation: None,
            engine_version: Some("2026.9.16-3".into()),
            engine_ordinal: Some([2026.0, 9.0, 16.0, 3.0, 0.0]),
            launch_profile: Some(profile(&["/plugin"])),
            restoring: None,
            memory_pressure: None,
            restoring: None,
            agent_dir: None,
            handover: None,
            install_path: None,
            install_present: None,
            runtime_build_id: None,
            reclaim_reason: None,
        }
    }
    #[test]
    fn foreign_writer_names_its_holder_after_the_detail() {
        let plain = HostEnsureRefusedError::new("/s", HostRefusalReason::ForeignWriter, None);
        assert!(plain.to_string().ends_with("then ensure again"));
        assert!(plain.to_string().contains("host stop --force"));
        let holder = HostHolder {
            pid: 4242,
            instance_id: "i".into(),
            generation: 1,
            process_start_time: None,
            engine_version: Some("2026.10.16".into()),
            launch_profile_id: None,
            writer_pid: None,
        };
        let held = HostEnsureRefusedError::new("/s", HostRefusalReason::ForeignWriter, None)
            .with_holder(holder);
        assert!(
            held.to_string()
                .ends_with("then ensure again (held by pid 4242, engine 2026.10.16)")
        );
        assert_eq!(held.holder.as_ref().map(|holder| holder.pid), Some(4242));
    }
    #[test]
    fn no_host_starts() {
        assert!(matches!(
            decide_host_action(&client(), None, HostDecisionPolicy::Never),
            HostDecision::Start {
                reason: StartReason::NoHost,
                ..
            }
        ));
    }
    #[test]
    fn own_dead_host_starts_with_own_reason() {
        let mut c = client();
        c.started_by_us = true;
        assert!(matches!(
            decide_host_action(&c, None, HostDecisionPolicy::Never),
            HostDecision::Start {
                reason: StartReason::RestartOwnHost,
                ..
            }
        ));
    }
    #[test]
    fn protocol_mismatch_refuses() {
        let mut h = host();
        h.protocol_version = 2.0;
        assert!(matches!(
            decide_host_action(&client(), Some(&h), HostDecisionPolicy::Upgrade),
            HostDecision::Refuse {
                reason: RefuseReason::Protocol,
                ..
            }
        ));
    }
    #[test]
    fn stopping_host_refuses_before_compatibility_checks() {
        let mut h = host();
        h.lifecycle = Some(HostLifecycle::Stopping);
        h.protocol_version = 99.0;
        assert!(matches!(
            decide_host_action(&client(), Some(&h), HostDecisionPolicy::Upgrade),
            HostDecision::Refuse {
                reason: RefuseReason::HostStopping,
                ..
            }
        ));
    }
    #[test]
    fn missing_capability_never_refuses() {
        let mut h = host();
        h.capabilities.clear();
        assert!(matches!(
            decide_host_action(&client(), Some(&h), HostDecisionPolicy::Never),
            HostDecision::Refuse {
                reason: RefuseReason::Capability,
                ..
            }
        ));
    }
    #[test]
    fn missing_capability_falls_back() {
        let mut h = host();
        h.capabilities.clear();
        assert!(matches!(
            decide_host_action(&client(), Some(&h), HostDecisionPolicy::Fallback),
            HostDecision::Fallback {
                reason: FallbackReason::Capability,
                ..
            }
        ));
    }
    #[test]
    fn missing_capability_upgrade_refuses() {
        let mut h = host();
        h.capabilities.clear();
        assert!(matches!(
            decide_host_action(&client(), Some(&h), HostDecisionPolicy::Upgrade),
            HostDecision::Refuse {
                reason: RefuseReason::Capability,
                ..
            }
        ));
    }
    #[test]
    fn host_without_handoff_reuses() {
        let mut h = host();
        h.capabilities
            .retain(|v| v != GENERATION_HANDOFF_CAPABILITY);
        assert!(matches!(
            decide_host_action(&client(), Some(&h), HostDecisionPolicy::Upgrade),
            HostDecision::Reuse {
                reason: ReuseReason::HandoffUnsupported,
                upgradeable: false,
                ..
            }
        ));
    }
    fn same_engine(version: &str) -> HostDecisionClient {
        let mut c = client();
        c.identity = engine_build_identity_from(&EngineBuildInput {
            version: version.into(),
            ..Default::default()
        });
        c.launch_profile = Some(profile(&["/plugin", "/members"]));
        c
    }
    fn serving(install_present: Option<bool>) -> HostProtocolInfo {
        HostProtocolInfo {
            install_present,
            ..host()
        }
    }
    // senpi#7086: another install of the same engine never displaces a host whose own install is still on disk, so two
    // live installs cannot hand the host back and forth; once the serving install is gone, a present one replaces it.
    #[test]
    fn the_same_engine_replaces_the_host_only_once_its_install_is_gone() {
        let decide = |client: &HostDecisionClient, present, policy| {
            serde_json::to_value(decide_host_action(client, Some(&serving(present)), policy))
                .expect("decision")
        };
        let same = same_engine("2026.9.16-3");
        assert_eq!(
            decide(&same, Some(true), HostDecisionPolicy::Upgrade),
            serde_json::json!({"action":"reuse","reason":"compatible","upgradeable":true,"warning":"profile_mismatch_attached"})
        );
        assert_eq!(
            decide(&same, Some(false), HostDecisionPolicy::Upgrade),
            serde_json::json!({"action":"handoff","reason":"install_gone","upgradeable":true})
        );
        assert_eq!(
            decide(&same, Some(false), HostDecisionPolicy::Never)["action"],
            "reuse"
        );
        assert_eq!(
            decide(&same, None, HostDecisionPolicy::Upgrade)["action"],
            "reuse"
        );
        let older = same_engine("2026.9.16");
        assert_eq!(
            decide(&older, Some(false), HostDecisionPolicy::Upgrade)["action"],
            "reuse"
        );
    }
    // senpi#7086: two live installs of one build alternating ensure decide reuse every time.
    #[test]
    fn two_present_installs_of_one_build_alternating_ensure_reuse_every_time() {
        let installs = [profile(&["/plugin"]), profile(&["/plugin", "/members"])];
        for round in 0..6 {
            let mut asking = same_engine("2026.9.16-3");
            asking.launch_profile = Some(installs[(round + 1) % 2].clone());
            let host = HostProtocolInfo {
                launch_profile: Some(installs[round % 2].clone()),
                ..serving(Some(true))
            };
            assert!(matches!(
                decide_host_action(&asking, Some(&host), HostDecisionPolicy::Upgrade),
                HostDecision::Reuse { .. }
            ));
        }
    }
    #[test]
    fn newer_engine_hands_off() {
        assert!(matches!(
            decide_host_action(&client(), Some(&host()), HostDecisionPolicy::Upgrade),
            HostDecision::Handoff {
                reason: HandoffReason::NewerEngine,
                ..
            }
        ));
    }
    #[test]
    fn same_release_newer_epoch_hands_off_profile() {
        let mut c = client();
        c.identity = engine_build_identity_from(&EngineBuildInput {
            version: "2026.9.16-3".into(),
            epoch: Some(200),
            sha7: None,
        });
        let mut h = host();
        h.engine_ordinal = Some([2026.0, 9.0, 16.0, 3.0, 100.0]);
        assert!(matches!(
            decide_host_action(&c, Some(&h), HostDecisionPolicy::Upgrade),
            HostDecision::Handoff {
                reason: HandoffReason::Profile,
                ..
            }
        ));
    }
    #[test]
    fn narrower_profile_never_hands_off() {
        let mut h = host();
        h.launch_profile = Some(profile(&["/plugin", "/members"]));
        assert!(matches!(
            decide_host_action(&client(), Some(&h), HostDecisionPolicy::Upgrade),
            HostDecision::Reuse {
                warning: Some(HostDecisionWarning::ProfileNarrowerAttached),
                ..
            }
        ));
    }
    #[test]
    fn absent_client_profile_reuses_with_warning() {
        let mut c = client();
        c.launch_profile = None;
        assert!(matches!(
            decide_host_action(&c, Some(&host()), HostDecisionPolicy::Upgrade),
            HostDecision::Reuse {
                warning: Some(HostDecisionWarning::ProfileMismatchAttached),
                ..
            }
        ));
    }
    #[test]
    fn older_wider_client_reuses_with_warning() {
        let mut c = client();
        c.identity.ordinal[2] = 15;
        c.launch_profile = Some(profile(&["/plugin", "/members"]));
        assert!(matches!(
            decide_host_action(&c, Some(&host()), HostDecisionPolicy::Upgrade),
            HostDecision::Reuse {
                warning: Some(HostDecisionWarning::ProfileMismatchAttached),
                ..
            }
        ));
    }
    #[test]
    fn equal_engine_reuses_without_warning() {
        let mut c = client();
        c.identity.ordinal = [2026, 9, 16, 3, 0];
        assert!(matches!(
            decide_host_action(&c, Some(&host()), HostDecisionPolicy::Upgrade),
            HostDecision::Reuse { warning: None, .. }
        ));
    }
    #[test]
    fn older_engine_reuses() {
        let mut c = client();
        c.identity.ordinal = [2026, 9, 16, 0, 0];
        assert!(matches!(
            decide_host_action(&c, Some(&host()), HostDecisionPolicy::Upgrade),
            HostDecision::Reuse { .. }
        ));
    }
    #[test]
    fn never_policy_gates_newer_engine() {
        assert!(matches!(
            decide_host_action(&client(), Some(&host()), HostDecisionPolicy::Never),
            HostDecision::Reuse { .. }
        ));
    }
    #[test]
    fn fallback_rejects_different_build() {
        assert!(matches!(
            decide_host_action(&client(), Some(&host()), HostDecisionPolicy::Fallback),
            HostDecision::Fallback {
                reason: FallbackReason::EngineMismatch,
                ..
            }
        ));
    }
    #[test]
    fn fallback_reuses_same_build() {
        let mut c = client();
        c.identity.text = "2026.9.16-3".into();
        assert!(matches!(
            decide_host_action(&c, Some(&host()), HostDecisionPolicy::Fallback),
            HostDecision::Reuse { .. }
        ));
    }
    #[test]
    fn windows_attaches_only() {
        let mut c = client();
        c.platform = "win32".into();
        assert!(matches!(
            decide_host_action(&c, Some(&host()), HostDecisionPolicy::Upgrade),
            HostDecision::Reuse {
                reason: ReuseReason::Win32AttachOnly,
                upgradeable: false,
                ..
            }
        ));
    }
    #[test]
    fn a_calver_client_never_supersedes_a_host_whose_ordinal_is_an_omo_version() {
        let mut h = host();
        h.engine_version = Some("5.1.78".into());
        h.engine_ordinal = Some([5.0, 1.0, 78.0, 0.0, 0.0]);
        assert_eq!(
            decide_host_action(&client(), Some(&h), HostDecisionPolicy::Upgrade),
            HostDecision::Reuse {
                reason: ReuseReason::Compatible,
                upgradeable: true,
                warning: None,
            }
        );
    }
    #[test]
    fn absent_host_ordinal_never_wins_upgrade() {
        let mut h = host();
        h.engine_ordinal = None;
        assert!(matches!(
            decide_host_action(&client(), Some(&h), HostDecisionPolicy::Upgrade),
            HostDecision::Reuse { .. }
        ));
    }
    #[test]
    fn one_unknown_epoch_reuses() {
        let mut c = client();
        c.identity.ordinal = [2026, 9, 16, 3, 200];
        assert!(matches!(
            decide_host_action(&c, Some(&host()), HostDecisionPolicy::Upgrade),
            HostDecision::Reuse { .. }
        ));
    }
    #[test]
    fn required_capabilities_are_exact() {
        assert_eq!(
            REQUIRED_HOST_CAPABILITIES,
            [
                "multi_session",
                "extension_events",
                "session_context",
                "session_kind"
            ]
        );
    }
    // senpi#8586 / omo#8975: an ensure that declares `no_extensions` refuses a running host that discovers extensions
    // (`profile_isolation_unmet`), never attaching to it or handing it off, and only reuses an isolated one.
    #[test]
    fn a_client_requiring_no_extensions_refuses_a_discovering_host() {
        let mut asking = client();
        asking.requires_no_extensions = true;
        let discovering = host();
        assert_eq!(
            serde_json::to_value(decide_host_action(
                &asking,
                Some(&discovering),
                HostDecisionPolicy::Upgrade
            ))
            .expect("decision"),
            serde_json::json!({"action":"refuse","reason":"profile_isolation_unmet","upgradeable":false})
        );
        let mut no_profile = host();
        no_profile.launch_profile = None;
        for policy in [
            HostDecisionPolicy::Upgrade,
            HostDecisionPolicy::Fallback,
            HostDecisionPolicy::Never,
        ] {
            assert_eq!(
                decide_host_action(&asking, Some(&no_profile), policy),
                HostDecision::Refuse {
                    reason: RefuseReason::ProfileIsolationUnmet,
                    upgradeable: false,
                }
            );
        }
        let mut isolated = host();
        let mut profile = isolated.launch_profile.clone().expect("profile");
        profile.profile_id = "isolated-profile".into();
        profile.core.no_extensions = true;
        isolated.launch_profile = Some(profile);
        assert!(!matches!(
            decide_host_action(&asking, Some(&isolated), HostDecisionPolicy::Upgrade),
            HostDecision::Refuse { .. }
        ));
        let mut without_requirement = client();
        without_requirement.requires_no_extensions = false;
        assert!(!matches!(
            decide_host_action(
                &without_requirement,
                Some(&discovering),
                HostDecisionPolicy::Upgrade
            ),
            HostDecision::Refuse {
                reason: RefuseReason::ProfileIsolationUnmet,
                ..
            }
        ));
    }
    fn isolated(extensions: &[&str]) -> RpcLaunchProfile {
        let mut p = profile(extensions);
        p.profile_id = format!("{}:no_extensions", p.profile_id);
        p.core.no_extensions = true;
        p
    }
    #[test]
    fn no_extensions_client_refuses_discovering_host_under_every_policy_and_platform() {
        let mut upgrade_client = client();
        upgrade_client.launch_profile = Some(isolated(&["/plugin"]));
        for policy in [
            HostDecisionPolicy::Upgrade,
            HostDecisionPolicy::Never,
            HostDecisionPolicy::Fallback,
        ] {
            assert_eq!(
                decide_host_action(&upgrade_client, Some(&host()), policy),
                HostDecision::Refuse {
                    reason: RefuseReason::ProfileIsolationUnmet,
                    upgradeable: false,
                }
            );
        }
        let mut attach_only = client();
        attach_only.launch_profile = None;
        attach_only.requires_no_extensions = true;
        assert_eq!(
            decide_host_action(&attach_only, Some(&host()), HostDecisionPolicy::Never),
            HostDecision::Refuse {
                reason: RefuseReason::ProfileIsolationUnmet,
                upgradeable: false,
            }
        );
        let mut no_profile_host = host();
        no_profile_host.launch_profile = None;
        assert_eq!(
            decide_host_action(
                &attach_only,
                Some(&no_profile_host),
                HostDecisionPolicy::Never
            ),
            HostDecision::Refuse {
                reason: RefuseReason::ProfileIsolationUnmet,
                upgradeable: false,
            }
        );
        let mut win_client = upgrade_client.clone();
        win_client.platform = "win32".into();
        assert_eq!(
            decide_host_action(&win_client, Some(&host()), HostDecisionPolicy::Upgrade),
            HostDecision::Refuse {
                reason: RefuseReason::ProfileIsolationUnmet,
                upgradeable: false,
            }
        );
        let err = HostEnsureRefusedError::new("/s", HostRefusalReason::ProfileIsolationUnmet, None);
        assert_eq!(err.reason.as_str(), "profile_isolation_unmet");
        assert!(err.detail().contains("core.no_extensions"));
    }
    #[test]
    fn no_extensions_isolation_is_preserved_across_handoff_and_reuse() {
        let mut isolated_host = host();
        isolated_host.launch_profile = Some(isolated(&["/plugin"]));

        // Discovering newer client never hands off an isolated host to a discovering successor.
        let discovering_newer = client();
        assert_eq!(
            decide_host_action(
                &discovering_newer,
                Some(&isolated_host),
                HostDecisionPolicy::Upgrade
            ),
            HostDecision::Reuse {
                reason: ReuseReason::Compatible,
                upgradeable: true,
                warning: Some(HostDecisionWarning::ProfileNarrowerAttached),
            }
        );

        // Attach-only discovering client still attaches to an isolated host.
        let mut attach_only = client();
        attach_only.launch_profile = None;
        assert_eq!(
            decide_host_action(
                &attach_only,
                Some(&isolated_host),
                HostDecisionPolicy::Never
            ),
            HostDecision::Reuse {
                reason: ReuseReason::Compatible,
                upgradeable: true,
                warning: Some(HostDecisionWarning::ProfileMismatchAttached),
            }
        );

        // Matching isolated newer client covers the isolated host and hands off cleanly.
        let mut isolated_newer = client();
        isolated_newer.launch_profile = Some(isolated(&["/plugin"]));
        assert_eq!(
            decide_host_action(
                &isolated_newer,
                Some(&isolated_host),
                HostDecisionPolicy::Upgrade
            ),
            HostDecision::Handoff {
                reason: HandoffReason::NewerEngine,
                upgradeable: true,
            }
        );

        // Same-engine isolated client reuses isolated host without warning.
        let mut isolated_same = same_engine("2026.9.16-3");
        isolated_same.launch_profile = Some(isolated(&["/plugin"]));
        assert_eq!(
            decide_host_action(
                &isolated_same,
                Some(&isolated_host),
                HostDecisionPolicy::Upgrade
            ),
            HostDecision::Reuse {
                reason: ReuseReason::Compatible,
                upgradeable: true,
                warning: None,
            }
        );
    }
}
