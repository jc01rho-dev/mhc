//! omo `packages/account-core/src/calls/show.ts`: account.show (first-party design 6.4). The stored
//! credential, the signed-out marker and the sync pin are read here and nowhere else; nothing reaches
//! the account service (omo#13440). The value is the record `omo account show` prints.

use futures::future::BoxFuture;
use sha2::{Digest, Sha256};

use super::outcome::{CallOutcome, Refusal};
use crate::machine_sign_in_decision::{
    CredentialReadState, MachineSignInDecision, decide_machine_sign_in,
};
use crate::protocol::{Credentials, DeviceRef, service_origin};
use crate::recovery_clock::{RecoveryClockReading, read_recovery_clock};
use crate::refresh_attempt::{eligible_attempt, eligible_legacy_attempt};
use crate::session::{DeviceServiceHandoff, MachineDeviceState, SessionError};
use crate::signed_out_marker::{SignedOutMarker, read_signed_out_marker, signed_out_marker_path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncState {
    Joined,
    NotJoined,
    CorruptPin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountShown {
    SignedIn {
        device: DeviceRef,
        refresh_state: String,
        sync: Option<SyncState>,
        storage: Option<String>,
    },
    SignedOut {
        signed_out: Option<SignedOutMarker>,
        device_service_unavailable: bool,
        held_device: Option<DeviceRef>,
        sync: Option<SyncState>,
        storage: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidAccount;

impl Refusal for InvalidAccount {
    fn code(&self) -> &str {
        "invalid_account"
    }
}

/// `Pick<CredentialStore, "read" | "storage">`.
pub trait ShownStore: Send + Sync {
    fn read(&self) -> BoxFuture<'_, Result<Option<Credentials>, SessionError>>;

    /// Where the shared sign-in lives, or would be kept (#7185b).
    fn storage(&self) -> Option<String> {
        None
    }
}

pub type SyncStateRead = dyn Fn(&str) -> BoxFuture<'static, SyncState> + Send + Sync;
pub type RecoveryClockRead = dyn Fn() -> Option<RecoveryClockReading> + Send + Sync;

pub struct ShowDependencies<'a> {
    pub api: &'a str,
    pub store: &'a dyn ShownStore,
    pub home: Option<String>,
    /// Whether this device joined memory sync for an account.
    pub sync_state: &'a SyncStateRead,
    /// Defaults to the OS recovery clock.
    pub recovery_clock: Option<&'a RecoveryClockRead>,
    /// The device service, shared with login preflight for split-brain recovery.
    pub device_service: Option<&'a dyn DeviceServiceHandoff>,
}

/// `uncertain` is in progress only while the original attempt is still eligible on this boot.
fn reported_refresh_state(
    current: &Credentials,
    origin: &str,
    clock: &RecoveryClockRead,
) -> Result<String, SessionError> {
    let state = current.refresh_state.as_deref().unwrap_or("ok");
    if state != "uncertain" {
        return Ok(state.to_string());
    }
    let Some(attempt) = current.refresh_attempt.as_ref() else {
        return Ok("expired".to_string());
    };
    if attempt.get("state").and_then(serde_json::Value::as_str) == Some("exhausted") {
        return Ok("expired".to_string());
    }
    let api = service_origin(origin).map_err(|error| SessionError::Other(Box::new(error)))?;
    let reading = clock();
    let token = &current.grant.token.refresh_token;
    let eligible = eligible_legacy_attempt(
        attempt,
        &api,
        &current.grant.device.id,
        token,
        reading.as_ref(),
    ) || current.grant.owner.as_ref().is_some_and(|owner| {
        eligible_attempt(attempt, &api, owner, token, reading.as_ref()).is_some()
    });
    Ok(if eligible { "uncertain" } else { "expired" }.to_string())
}

fn credential_id(api: &str) -> Result<String, SessionError> {
    let origin = service_origin(api).map_err(|error| SessionError::Other(Box::new(error)))?;
    Ok(Sha256::digest(origin.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

pub async fn account_show(
    deps: &ShowDependencies<'_>,
    account: Option<&str>,
) -> Result<CallOutcome<AccountShown, InvalidAccount>, SessionError> {
    if account == Some("") {
        return Ok(CallOutcome::refused_with(InvalidAccount));
    }
    let (current, unreadable) = match deps.store.read().await {
        Ok(current) => (current, None),
        Err(error @ SessionError::InvalidState { .. }) => (None, Some(error)),
        Err(error) => return Err(error),
    };
    let machine = match deps.device_service {
        Some(service) if current.is_none() => service.machine_device().await,
        _ => MachineDeviceState::Absent,
    };
    let credential = match (&current, &unreadable) {
        (Some(_), _) => CredentialReadState::Usable,
        (None, Some(_)) => CredentialReadState::Unreadable,
        (None, None) => CredentialReadState::Missing,
    };
    let decision = decide_machine_sign_in(
        credential,
        current.as_ref().map(|current| &current.grant.device),
        &machine,
    );
    if let Some(error) = unreadable
        && !matches!(decision, MachineSignInDecision::HeldByDeviceService { .. })
    {
        return Err(error);
    }
    let sync = match account {
        Some(account) => Some((deps.sync_state)(account).await),
        None => None,
    };
    let storage = deps.store.storage();
    if let Some(current) = &current
        && let MachineSignInDecision::SignedIn { device } = &decision
    {
        let clock = deps.recovery_clock.unwrap_or(&read_recovery_clock);
        return Ok(CallOutcome::ok(AccountShown::SignedIn {
            device: device.clone(),
            refresh_state: reported_refresh_state(current, deps.api, clock)?,
            sync,
            storage,
        }));
    }
    let home = deps.home.clone().unwrap_or_else(|| {
        let platform = if cfg!(windows) { "win32" } else { "linux" };
        crate::account_home::user_home_dir(&|key| std::env::var(key).ok(), platform)
    });
    let signed_out =
        read_signed_out_marker(&signed_out_marker_path(&home, &credential_id(deps.api)?));
    let device_service_unavailable = matches!(decision, MachineSignInDecision::Blocked { .. });
    let held_device = match decision {
        MachineSignInDecision::HeldByDeviceService { device } => Some(device),
        _ => None,
    };
    Ok(CallOutcome::ok(AccountShown::SignedOut {
        signed_out,
        device_service_unavailable,
        held_device,
        sync,
        storage,
    }))
}
