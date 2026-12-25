//! omo `machine-sign-in-decision.test.ts`: the whole credential by device-service truth table.

use account_core::machine_sign_in_decision::{
    BlockedReason, CredentialReadState, MachineSignInDecision, decide_machine_sign_in,
};
use account_core::protocol::DeviceRef;
use account_core::session::MachineDeviceState;

fn device(id: &str) -> DeviceRef {
    DeviceRef {
        id: id.to_string(),
        name: id.to_string(),
    }
}

#[test]
fn every_credential_state_against_an_absent_a_held_and_an_unreachable_device_service() {
    let cli = device("cli-device");
    let services = [
        MachineDeviceState::Absent,
        MachineDeviceState::Held {
            device: device("held-device"),
        },
        MachineDeviceState::Unknown {
            reason: "timed_out".to_string(),
            endpoint: None,
        },
    ];
    let signed_in = MachineSignInDecision::SignedIn {
        device: cli.clone(),
    };
    let held = MachineSignInDecision::HeldByDeviceService {
        device: device("held-device"),
    };
    let unknown = MachineSignInDecision::Blocked {
        reason: BlockedReason::DeviceServiceUnknown,
    };
    let blocked = MachineSignInDecision::Blocked {
        reason: BlockedReason::CredentialUnreadable,
    };
    let rows = [
        (
            CredentialReadState::Usable,
            [signed_in.clone(), signed_in.clone(), signed_in],
        ),
        (
            CredentialReadState::Missing,
            [
                MachineSignInDecision::SignedOut,
                held.clone(),
                unknown.clone(),
            ],
        ),
        (
            CredentialReadState::Unreadable,
            [blocked.clone(), held, unknown],
        ),
        (
            CredentialReadState::Locked,
            [blocked.clone(), blocked.clone(), blocked],
        ),
    ];
    for (credential, expected) in rows {
        let local = (credential == CredentialReadState::Usable).then_some(&cli);
        let actual = services
            .each_ref()
            .map(|service| decide_machine_sign_in(credential, local, service));
        assert_eq!(actual, expected, "{credential:?}");
    }
}
