//! Asking the predecessor of a handoff to drain, once the successor owns the socket
//! (senpi `host-predecessor-drain.ts`, senpi#7044).
//!
//! A predecessor that granted the handoff is shown its grant over the connection it was issued on, and is never
//! signalled: it ignores a bare SIGUSR1. One from before the grant (`generation_handoff`) gets the signal, sent to the
//! pid its record proved and only because it advertised that it survives it. A predecessor that grants handoffs but
//! could not be asked (its child unresponsive) is sent nothing: its supervisor drains once it sees the public socket
//! taken (`host_supersession`).
use crate::host_decision::{HandoffSupport, handoff_support};
use crate::host_handoff_admission_request::{AdmittedDrainOutcome, HeldAdmission};
use crate::host_protocol_info::HostProtocolInfo;

/// How long the predecessor is given to confirm the drain it admitted; it drains on losing the socket either way.
const ADMITTED_DRAIN_TIMEOUT_MS: u64 = 10_000;

pub async fn request_predecessor_drain(
    pid: u32,
    host: &HostProtocolInfo,
    admission: Option<&mut HeldAdmission>,
    socket: &str,
) {
    let Some(admission) = admission else {
        if handoff_support(&host.capabilities) == Some(HandoffSupport::Legacy) {
            #[cfg(unix)]
            {
                let _ = crate::host_stop::signal_generation(pid, rustix::process::Signal::USR1);
            }
            #[cfg(not(unix))]
            let _ = pid;
        }
        return;
    };
    if admission.drain(ADMITTED_DRAIN_TIMEOUT_MS).await != AdmittedDrainOutcome::Unconfirmed {
        return;
    }
    eprintln!(
        "generation handoff: the host replaced on {socket} (pid {pid}) did not confirm the drain it admitted; it drains itself on losing the public socket"
    );
}
