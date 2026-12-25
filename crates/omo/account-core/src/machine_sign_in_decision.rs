//! omo `packages/account-core/src/machine-sign-in-decision.ts`: the local credential read and the
//! device-service read are one signed-in decision.

use crate::protocol::DeviceRef;
use crate::session::MachineDeviceState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialReadState {
    Usable,
    Missing,
    Unreadable,
    Locked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockedReason {
    CredentialUnreadable,
    DeviceServiceUnknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MachineSignInDecision {
    SignedIn { device: DeviceRef },
    SignedOut,
    HeldByDeviceService { device: DeviceRef },
    Blocked { reason: BlockedReason },
}

/// The single local truth table of account show and login preflight.
///
/// Only a missing credential and confirmed absence allow enrollment. A local device record is not
/// a usable session, and replacing it would create a different device and relay address.
#[must_use]
pub fn decide_machine_sign_in(
    credential: CredentialReadState,
    credential_device: Option<&DeviceRef>,
    device_service: &MachineDeviceState,
) -> MachineSignInDecision {
    let blocked = |reason| MachineSignInDecision::Blocked { reason };
    match (credential, credential_device) {
        (CredentialReadState::Usable, Some(device)) => {
            return MachineSignInDecision::SignedIn {
                device: device.clone(),
            };
        }
        (CredentialReadState::Usable | CredentialReadState::Locked, _) => {
            return blocked(BlockedReason::CredentialUnreadable);
        }
        (CredentialReadState::Missing | CredentialReadState::Unreadable, _) => {}
    }
    match device_service {
        MachineDeviceState::Unknown { .. } => blocked(BlockedReason::DeviceServiceUnknown),
        MachineDeviceState::Held { device } => MachineSignInDecision::HeldByDeviceService {
            device: device.clone(),
        },
        MachineDeviceState::Absent if credential == CredentialReadState::Unreadable => {
            blocked(BlockedReason::CredentialUnreadable)
        }
        MachineDeviceState::Absent => MachineSignInDecision::SignedOut,
    }
}
