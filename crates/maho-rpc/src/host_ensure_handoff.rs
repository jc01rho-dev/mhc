//! The replacement of a generation whose child stopped answering new connections (senpi
//! `modes/rpc/host-ensure-handoff.ts` `replaceUnresponsiveGeneration`, oh-my-openagent#14659). It brings a successor
//! up on the public socket and asks the unresponsive generation to DRAIN, which ends no work (I1). The upgrade handoff
//! stays in `host_ensure::ensure_prepared_host`.

use crate::host_daemon_registration::RegisteredHost;
use crate::host_decision::HostRefusalReason;
use crate::host_ensure::EnsuredHost;
use crate::host_handoff::HandoffOptions;
use crate::host_protocol_info::HostProtocolInfo;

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
    let inherited = isolated_like(handoff, recorded.core.no_extensions);
    match crate::host_handoff::handoff_host_locked(socket, agent_dir, inherited).await? {
        Ok(successor) => Ok(EnsuredHost::HandedOff(successor)),
        Err(_) => Ok(EnsuredHost::Refused(
            HostRefusalReason::HostUnresponsive.as_str(),
        )),
    }
}

/// `handoff` with `--no-extensions` added when the generation being replaced ran without discovery. Its successor's
/// recorded profile is then derived from the args it really runs (`successor_launch_profile_id`).
fn isolated_like(mut handoff: HandoffOptions, isolated: bool) -> HandoffOptions {
    if !isolated || handoff.host_args.iter().any(|arg| arg == "--no-extensions") {
        return handoff;
    }
    handoff.host_args.push("--no-extensions".into());
    handoff.launch_profile_id = String::new();
    handoff
}
