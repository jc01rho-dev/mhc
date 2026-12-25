//! omo `calls/show.test.ts`: account.show and login preflight answer from one machine decision.

use std::sync::Arc;

use account_core::calls::outcome::CallOutcome;
use account_core::calls::show::{
    AccountShown, ShowDependencies, ShownStore, SyncState, account_show,
};
use account_core::protocol::{Credentials, DeviceRef, Grant, Token};
use account_core::recovery_clock::RecoveryClockReading;
use account_core::refresh_attempt::LOOKUP_BUDGET_MS;
use account_core::session::{DeviceServiceHandoff, MachineDeviceState, SessionError};
use account_core::signed_out_marker::{signed_out_marker_path, write_signed_out_marker};
use futures::FutureExt;
use futures::executor::block_on;
use futures::future::BoxFuture;
use sha2::{Digest, Sha256};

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

const API: &str = "https://api.omo.dev";
const BOOT: &str = "0f3c2a4e-1b2d-4c5e-8f90-123456789abc";

fn sha256(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A usable sign-in with the given refresh journal.
struct Refreshing {
    state: &'static str,
    attempt: Option<serde_json::Value>,
}

impl ShownStore for Refreshing {
    fn read(&self) -> BoxFuture<'_, Result<Option<Credentials>, SessionError>> {
        let current = Credentials {
            refresh_state: Some(self.state.to_string()),
            refresh_attempt: self.attempt.clone(),
            ..credentials()
        };
        async move { Ok(Some(current)) }.boxed()
    }
}

/// The writer-protocol-1 journal of an attempt first sent at wall time 1_000_000.
fn legacy_attempt(state: &str) -> serde_json::Value {
    serde_json::json!({
        "writerProtocol": 1,
        "state": state,
        "deviceId": "cli-device",
        "origin": API,
        "refreshTokenHash": sha256("refresh"),
        "idempotencyKey": "k".repeat(43),
        "firstSend": {"wallTimeMs": 1_000_000, "continuousTimeMs": 50_000.0, "bootId": BOOT},
        "deadline": 1_000_000 + LOOKUP_BUDGET_MS,
    })
}

fn refresh_state_after(store: &Refreshing, elapsed_ms: i64) -> String {
    let clock = move || {
        Some(RecoveryClockReading {
            wall_time_ms: 1_000_000 + elapsed_ms,
            continuous_time_ms: 50_000.0 + elapsed_ms as f64,
            boot_id: BOOT.to_string(),
        })
    };
    let sync_state = |_: &str| async { SyncState::NotJoined }.boxed();
    let outcome = block_on(account_show(
        &ShowDependencies {
            api: API,
            store,
            home: None,
            sync_state: &sync_state,
            recovery_clock: Some(&clock),
            device_service: None,
        },
        None,
    ))
    .expect("shown");
    match outcome {
        CallOutcome::Ok(AccountShown::SignedIn { refresh_state, .. }) => refresh_state,
        other => panic!("not signed in: {other:?}"),
    }
}

#[test]
fn an_uncertain_refresh_is_in_progress_only_while_its_attempt_may_be_looked_up() {
    let uncertain = |attempt| Refreshing {
        state: "uncertain",
        attempt,
    };
    let sent = uncertain(Some(legacy_attempt("sent_unknown")));
    assert_eq!(refresh_state_after(&sent, 1_000), "uncertain");
    assert_eq!(refresh_state_after(&sent, LOOKUP_BUDGET_MS), "expired");
    let exhausted = uncertain(Some(legacy_attempt("exhausted")));
    assert_eq!(refresh_state_after(&exhausted, 1_000), "expired");
    assert_eq!(refresh_state_after(&uncertain(None), 1_000), "expired");
    let other = Refreshing {
        state: "expired",
        attempt: Some(legacy_attempt("sent_unknown")),
    };
    assert_eq!(refresh_state_after(&other, 1_000), "expired");
}

#[test]
fn a_signed_out_answer_carries_the_marker_the_sync_state_and_an_unavailable_service() {
    let home = tempfile::tempdir().expect("home");
    let home = home.path().to_string_lossy().into_owned();
    write_signed_out_marker(
        &signed_out_marker_path(&home, &sha256(API)),
        Some("old-device"),
    )
    .expect("marker");
    let sync_state = |account: &str| {
        let joined = account == "acct_1";
        async move {
            if joined {
                SyncState::Joined
            } else {
                SyncState::NotJoined
            }
        }
        .boxed()
    };
    for (machine, unavailable) in [
        (MachineDeviceState::Absent, false),
        (
            MachineDeviceState::Unknown {
                reason: "no answer".to_string(),
                endpoint: None,
            },
            true,
        ),
    ] {
        let service = Service(machine);
        let deps = ShowDependencies {
            api: API,
            store: &Stored::Nothing,
            home: Some(home.clone()),
            sync_state: &sync_state,
            recovery_clock: None,
            device_service: Some(&service),
        };
        let shown = block_on(account_show(&deps, Some("acct_1"))).expect("shown");
        let CallOutcome::Ok(AccountShown::SignedOut {
            signed_out,
            device_service_unavailable,
            held_device,
            sync,
            ..
        }) = shown
        else {
            panic!("not signed out: {shown:?}");
        };
        let marker = signed_out.expect("marker");
        assert_eq!(marker.device.as_deref(), Some("old-device"));
        assert_eq!(device_service_unavailable, unavailable);
        assert_eq!(held_device, None);
        assert_eq!(sync, Some(SyncState::Joined));

        let empty = block_on(account_show(&deps, Some(""))).expect("answered");
        assert!(matches!(empty, CallOutcome::Refused(_)), "{empty:?}");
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
