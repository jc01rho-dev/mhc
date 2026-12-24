//! omo `calls/show.test.ts`: account.show and login preflight answer from one machine decision.

use std::sync::Arc;

use account_core::calls::outcome::CallOutcome;
use account_core::calls::show::{
    AccountShown, ShowDependencies, ShownStore, SyncState, account_show,
};
use account_core::protocol::{Credentials, DeviceRef, Grant, Token};
use account_core::session::{DeviceServiceHandoff, MachineDeviceState, SessionError};
use futures::FutureExt;
use futures::executor::block_on;
use futures::future::BoxFuture;

#[derive(Clone, Copy)]
enum Stored {
    Nothing,
    Usable,
    Unreadable,
}

impl ShownStore for Stored {
    fn read(&self) -> BoxFuture<'_, Result<Option<Credentials>, SessionError>> {
        let answer = match self {
            Self::Nothing => Ok(None),
            Self::Usable => Ok(Some(credentials())),
            Self::Unreadable => Err(SessionError::InvalidState {
                message: "damaged".to_string(),
            }),
        };
        async move { answer }.boxed()
    }
}

struct Service(MachineDeviceState);

impl DeviceServiceHandoff for Service {
    fn adopt<'a>(&'a self, _: &'a Credentials) -> BoxFuture<'a, ()> {
        async {}.boxed()
    }

    fn forget(&self) -> BoxFuture<'_, ()> {
        async {}.boxed()
    }

    fn machine_device(&self) -> BoxFuture<'_, MachineDeviceState> {
        async move { self.0.clone() }.boxed()
    }
}

fn credentials() -> Credentials {
    Credentials {
        grant: Grant {
            token: Token {
                access_token: "access".to_string(),
                access_token_expires_at: "2999-01-01T00:00:00.000Z".to_string(),
                refresh_token: "refresh".to_string(),
            },
            device: device("cli-device"),
            offline_grant: None,
            owner: None,
            writer_floor: None,
            fresh_authorization_proof: None,
        },
        signing_private_key: "signing".to_string(),
        sealing_private_key: "sealing".to_string(),
        refresh_state: None,
        credential_generation: None,
        account_id: None,
        refresh_attempt: None,
    }
}

fn device(id: &str) -> DeviceRef {
    DeviceRef {
        id: id.to_string(),
        name: id.to_string(),
    }
}

fn show(stored: Stored, service: MachineDeviceState) -> Result<AccountShown, SessionError> {
    let home = tempfile::tempdir().expect("home");
    let service = Service(service);
    let sync_state = Arc::new(|_: &str| async { SyncState::NotJoined }.boxed());
    let outcome = block_on(account_show(
        &ShowDependencies {
            api: "https://api.omo.dev",
            store: &stored,
            home: Some(home.path().to_string_lossy().into_owned()),
            sync_state: sync_state.as_ref(),
            recovery_clock: None,
            device_service: Some(&service),
        },
        None,
    ))?;
    match outcome {
        CallOutcome::Ok(shown) => Ok(shown),
        CallOutcome::Refused(refusal) => panic!("refused: {refusal:?}"),
    }
}

fn held() -> MachineDeviceState {
    MachineDeviceState::Held {
        device: device("held-device"),
    }
}

#[test]
fn a_held_device_without_a_usable_credential_reports_its_exact_id_and_is_not_signed_in() {
    for stored in [Stored::Nothing, Stored::Unreadable] {
        let shown = show(stored, held()).expect("shown");
        assert_eq!(
            shown,
            AccountShown::SignedOut {
                signed_out: None,
                device_service_unavailable: false,
                held_device: Some(device("held-device")),
                sync: None,
                storage: None,
            }
        );
    }
}

#[test]
fn an_unreadable_credential_nothing_else_holds_stays_an_error() {
    let result = show(Stored::Unreadable, MachineDeviceState::Absent);
    assert!(matches!(result, Err(SessionError::InvalidState { .. })));
}

#[test]
fn a_usable_credential_is_signed_in_whatever_the_device_service_says() {
    let shown = show(Stored::Usable, held()).expect("shown");
    assert_eq!(
        shown,
        AccountShown::SignedIn {
            device: device("cli-device"),
            refresh_state: "ok".to_string(),
            sync: None,
            storage: None,
        }
    );
}
