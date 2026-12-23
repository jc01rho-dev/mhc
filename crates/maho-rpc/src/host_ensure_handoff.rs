//! The replacement of a generation whose child stopped answering new connections (senpi
//! `modes/rpc/host-ensure-handoff.ts` `replaceUnresponsiveGeneration`, oh-my-openagent#14659). It brings a successor
//! up on the public socket and asks the unresponsive generation to DRAIN, which ends no work (I1). The upgrade handoff
//! stays in `host_ensure::ensure_prepared_host`.

use crate::host_daemon_registration::RegisteredHost;
use crate::host_decision::HostRefusalReason;
use crate::host_ensure::EnsuredHost;
use crate::host_handoff::HandoffOptions;
use crate::host_protocol_info::{HostProtocolInfo, RpcLaunchProfile};

/// A generation whose supervisor answers `lifecycle: "unresponsive"` refuses every new request, so attaching to it is
/// never an answer: a successor takes the socket and the unresponsive generation drains, keeping every turn it holds.
/// Only the generation this endpoint's registration (`registered`, the record about this socket) names is replaced;
/// a refused replacement is the refusal `host_unresponsive`, and nothing is launched for a generation that recorded
/// no launch profile (`launch_profile_unknown`, senpi#8586).
pub async fn replace_unresponsive_generation(
    socket: &str,
    agent_dir: &std::path::Path,
    handoff: HandoffOptions,
    protocol: &HostProtocolInfo,
    registered: Option<&RegisteredHost>,
) -> std::io::Result<EnsuredHost> {
    if registered.is_none_or(|registered| {
        protocol.instance_id.as_deref() != Some(registered.instance_id.as_str())
    }) {
        return Ok(EnsuredHost::Refused(
            HostRefusalReason::HostUnresponsive.as_str(),
        ));
    }
    // The successor inherits the dead generation's isolation, never this client's: a client that discovers extensions
    // would otherwise reopen every retained session of an isolated host with discovery on (senpi#8586). Without a
    // recorded profile there is nothing to inherit from, so nothing is guessed.
    let Some(recorded) = protocol.launch_profile.as_ref() else {
        return Ok(EnsuredHost::Refused(
            HostRefusalReason::LaunchProfileUnknown.as_str(),
        ));
    };
    let inherited = isolated_like(handoff, recorded);
    match crate::host_handoff::handoff_host_locked(socket, agent_dir, inherited).await? {
        Ok(successor) => Ok(EnsuredHost::HandedOff(successor)),
        Err(_) => Ok(EnsuredHost::Refused(
            HostRefusalReason::HostUnresponsive.as_str(),
        )),
    }
}

/// `handoff` for the successor of a generation that ran without extension discovery: `--no-extensions` and exactly the
/// extensions that generation loaded, never one this client named. Its retained sessions reopen in the successor, so
/// they must get the isolation they started with; a client that needs other extensions gets a fresh host, not these
/// sessions. A generation with discovery on is replaced with `handoff` as it is. The successor's recorded profile is
/// derived from the args it really runs (`successor_launch_profile_id`).
fn isolated_like(mut handoff: HandoffOptions, recorded: &RpcLaunchProfile) -> HandoffOptions {
    if !recorded.core.no_extensions {
        return handoff;
    }
    let mut kept = Vec::with_capacity(handoff.host_args.len());
    let mut args = handoff.host_args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--extension" || arg == "-e" {
            args.next();
            continue;
        }
        if arg != "--no-extensions" && arg != "-ne" {
            kept.push(arg);
        }
    }
    for path in &recorded.core.extensions {
        kept.push("--extension".into());
        kept.push(path.clone());
    }
    kept.push("--no-extensions".into());
    handoff.host_args = kept;
    handoff.launch_profile_id = String::new();
    handoff
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolated_successor_replaces_every_isolation_spelling_and_keeps_the_recorded_extensions() {
        let recorded = RpcLaunchProfile {
            profile_id: String::new(),
            core: crate::host_protocol_info::RpcLaunchProfileCore {
                extensions: vec!["/recorded.js".into()],
                multi_session: true,
                no_extensions: true,
                session_runtime: crate::host_protocol_info::SessionRuntimeKind::InProcess,
            },
        };
        let handoff = HandoffOptions {
            host_args: vec![
                "--extension".into(),
                "/replacement.js".into(),
                "-ne".into(),
                "--no-extensions".into(),
                "-e".into(),
                "/short.js".into(),
            ],
            policy: None,
            env: Default::default(),
            expected_runtime_build_id: None,
            launch_profile_id: "before".into(),
            readiness_ms: 0,
            launch: None,
            allow_downgrade: false,
        };
        let result = isolated_like(handoff, &recorded);
        assert_eq!(
            result.host_args,
            vec!["--extension", "/recorded.js", "--no-extensions"]
        );
        assert!(result.launch_profile_id.is_empty());
    }
}
