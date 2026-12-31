//! Port of `packages/omo-native/device-service-handoff.ts` and
//! `packages/device-service-core/src/hand-device-keys.ts` (`connectOrNotRunning`, `handDeviceKeys`).

use std::cmp::Ordering;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use device_service_core::hand_device_keys::device_service_endpoint_path;
use device_service_core::local_api::transport::is_service_not_running;
use device_service_core::local_api::{
    ClientInfo, ConnectOptions, LocalApiClient, LocalApiError, connect_local_api,
};
use device_service_core::release::version::compare_versions;
use serde_json::{Value, json};

use crate::account_store::{BoxFuture, CredentialDevice, Credentials};
use crate::context::{LineSink, semver_of};

pub const ADOPT_ACCOUNT_MIN_SERVICE_VERSION: &str = "0.1.3";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldDeviceCredential {
    pub device: CredentialDevice,
    pub signing_private_key: String,
    pub sealing_private_key: String,
    pub account: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandWhen {
    Always,
    NotAdopted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandOutcome {
    Adopted,
    AlreadyAdopted,
    NotRunning,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MachineDeviceState {
    Absent,
    Held {
        device: CredentialDevice,
    },
    Unknown {
        reason: String,
        endpoint: Option<PathBuf>,
    },
}

pub trait HandoffClient: Send + Sync + 'static {
    fn service_version(&self) -> &str;
    fn status(&self) -> BoxFuture<'_, Result<Value, LocalApiError>>;
    fn adopt(
        &self,
        credential: &HeldDeviceCredential,
    ) -> BoxFuture<'_, Result<Value, LocalApiError>>;
    fn forget(&self) -> BoxFuture<'_, Result<(), LocalApiError>>;
    fn close(&self) -> BoxFuture<'_, ()>;
}

pub fn accepts_adopt_account(service_version: &str) -> bool {
    compare_versions(service_version, ADOPT_ACCOUNT_MIN_SERVICE_VERSION)
        .is_ok_and(|order| order >= Ordering::Equal)
}

impl HandoffClient for LocalApiClient {
    fn service_version(&self) -> &str {
        LocalApiClient::service_version(self)
    }

    fn status(&self) -> BoxFuture<'_, Result<Value, LocalApiError>> {
        Box::pin(LocalApiClient::status(self))
    }

    fn adopt(
        &self,
        credential: &HeldDeviceCredential,
    ) -> BoxFuture<'_, Result<Value, LocalApiError>> {
        let mut params = json!({
            "device": { "id": credential.device.id, "name": credential.device.name },
            "signing_private_key": credential.signing_private_key,
            "sealing_private_key": credential.sealing_private_key,
        });
        if !credential.account.is_empty() && accepts_adopt_account(self.service_version()) {
            params["account"] = Value::String(credential.account.clone());
        }
        Box::pin(async move { self.request("device.adopt", params).await })
    }

    fn forget(&self) -> BoxFuture<'_, Result<(), LocalApiError>> {
        Box::pin(LocalApiClient::forget_device(self))
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(LocalApiClient::close(self))
    }
}

/// Why a connection to the device service's endpoint failed (omo#14471 `ConnectFailure`): the
/// typed cause handed to the on-failure channel instead of being flattened into "not running".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectFailure {
    DeadEndpoint,
    Refused,
    Unreadable,
    TimedOut,
    Failed,
}

impl ConnectFailure {
    /// The machine code upstream `hand-device-keys.ts` pairs with each cause.
    pub fn code(self) -> &'static str {
        match self {
            Self::DeadEndpoint => "dead_endpoint",
            Self::Refused => "refused",
            Self::Unreadable => "unreadable",
            Self::TimedOut => "timed_out",
            Self::Failed => "failed",
        }
    }

    /// The human phrase upstream `NOT_HANDED` pairs with each cause.
    pub fn phrase(self) -> &'static str {
        match self {
            Self::DeadEndpoint => "the device service is not running",
            Self::Refused => "the device service refused this client",
            Self::Unreadable => {
                "the device service's state files are missing or not readable as you"
            }
            Self::TimedOut => "the device service did not answer in time",
            Self::Failed => "the device service could not be reached",
        }
    }
}

fn classify_connect_failure(error: &LocalApiError) -> ConnectFailure {
    if is_service_not_running(error) {
        ConnectFailure::DeadEndpoint
    } else if error.is("refused") || error.is("server_proof_invalid") {
        ConnectFailure::Refused
    } else if error.is("insecure_state_dir") {
        ConnectFailure::Unreadable
    } else if error.is("handshake_timeout") || error.is("request_timeout") {
        ConnectFailure::TimedOut
    } else {
        ConnectFailure::Failed
    }
}

/// omo#14471: the line a failed key hand-over leaves for the person. It names the reason (a typed
/// connect cause, or the service's own error) and the step that clears it. The fork's equivalent of
/// upstream's `omo remote enable` is `mhc remote enable`, and its CLI is `mhc`, not `omo`.
fn not_handed_line(reason: &str) -> String {
    format!(
        "OmO device service: this sign-in did not reach it, so remote sessions stay signed out on this device: {reason}. Run `mhc remote enable`, then start mhc once to hand the sign-in over."
    )
}

/// omo#14471: the typed connect cause and its detail, for a caller that reports them to the person
/// instead of the generic "treated as not running" log line.
pub type OnConnectFailure = Arc<dyn Fn(ConnectFailure, &str) + Send + Sync>;

pub async fn connect_or_not_running<C, F, Fut>(
    connect: F,
    log: Option<&LineSink>,
    on_failure: Option<&OnConnectFailure>,
) -> Option<C>
where
    C: HandoffClient,
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<C, LocalApiError>>,
{
    match connect().await {
        Ok(client) => Some(client),
        Err(error) => {
            let cause = classify_connect_failure(&error);
            // omo#14471: a caller that reports the failure to the person gets the typed cause via
            // this channel; the generic "treated as not running" line stays for callers without one.
            if let Some(on_failure) = on_failure {
                on_failure(cause, &error.reason);
            } else if let Some(log) = log {
                log(&format!(
                    "OmO device service: {}, treated as not running ({}).",
                    cause.code(),
                    error.reason
                ));
            }
            None
        }
    }
}

fn is_adopted(status: &Value) -> bool {
    status.get("device").is_some_and(|device| !device.is_null())
        && status.get("state").and_then(Value::as_str) != Some("sign_in_required")
}

pub async fn hand_device_keys<C, F, Fut>(
    state_dir: &Path,
    connect: F,
    credential: &HeldDeviceCredential,
    when: HandWhen,
    log: Option<&LineSink>,
    on_failure: Option<&OnConnectFailure>,
) -> Result<HandOutcome, LocalApiError>
where
    C: HandoffClient,
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<C, LocalApiError>>,
{
    if !device_service_endpoint_path(state_dir).exists() {
        return Ok(HandOutcome::NotRunning);
    }
    let Some(service) = connect_or_not_running(connect, log, on_failure).await else {
        return Ok(HandOutcome::NotRunning);
    };
    let result = async {
        if when == HandWhen::NotAdopted && is_adopted(&service.status().await?) {
            return Ok(HandOutcome::AlreadyAdopted);
        }
        let _ = service.adopt(credential).await?;
        Ok(HandOutcome::Adopted)
    }
    .await;
    service.close().await;
    result
}

/// omo#17814: the local identity file OmO Desktop reads to tell whether the device service holds
/// this device.
const DEVICE_IDENTITY_FILE: &str = "device-identity.json";

/// omo#17814: a device service that did not run during logout would name the signed-out device again
/// at its next start, so the identity it left is cleared. A filesystem error never fails a logout;
/// `announce` writes upstream's clearing line (no endpoint file at all), and a file that could not be
/// removed is logged with its path so a stale identity is never left without a trace.
fn clear_device_identity(state_dir: &Path, log: Option<&LineSink>, announce: bool) {
    let identity = state_dir.join(DEVICE_IDENTITY_FILE);
    if !identity.exists() {
        return;
    }
    match std::fs::remove_file(&identity) {
        Ok(()) => {
            if announce && let Some(log) = log {
                log(
                    "OmO device service: it was not running during logout; cleared the local device identity",
                );
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            if let Some(log) = log {
                log(&format!(
                    "OmO device service: could not clear the local device identity at {} ({error})",
                    identity.display()
                ));
            }
        }
    }
}

pub async fn forget_device_service<C, F, Fut>(
    state_dir: &Path,
    connect: F,
    log: Option<&LineSink>,
) -> Result<(), LocalApiError>
where
    C: HandoffClient,
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<C, LocalApiError>>,
{
    if !device_service_endpoint_path(state_dir).exists() {
        clear_device_identity(state_dir, log, true);
        return Ok(());
    }
    // omo#17814: only a service confirmed not running (a dead endpoint) left an identity nobody holds.
    // Any other connect failure (a refusal, a timeout, an unreadable state dir) keeps the file: the
    // service may still run and hold the device, and its `forget` was never delivered.
    let cause: Arc<std::sync::Mutex<Option<ConnectFailure>>> =
        Arc::new(std::sync::Mutex::new(None));
    let recorded = Arc::clone(&cause);
    let reporter = log.cloned();
    let on_failure: OnConnectFailure = Arc::new(move |failure: ConnectFailure, reason: &str| {
        *recorded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(failure);
        if let Some(log) = &reporter {
            log(&format!(
                "OmO device service: {}, treated as not running ({}).",
                failure.code(),
                reason
            ));
        }
    });
    let Some(service) = connect_or_not_running(connect, log, Some(&on_failure)).await else {
        let cause = *cause
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cause == Some(ConnectFailure::DeadEndpoint) {
            clear_device_identity(state_dir, log, false);
        }
        return Ok(());
    };
    let result = service.forget().await;
    service.close().await;
    result
}

/// Why renewing a stored sign-in before a hand-over did not produce a live credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandOverRenewError {
    /// The account service ended this sign-in; the store was cleared and the device service forgot the device.
    Ended(String),
    /// Any other failure; the device service gets nothing and the caller reports the hand-off failure.
    Other(String),
}

/// `renew`: answers a stored sign-in with a live token, `None` once signed out. The hand-off asks it
/// only when a service runs and the sign-in names no account, which is the one case that needs the token.
pub type HandOverRenew<'a> =
    Box<dyn FnOnce() -> BoxFuture<'a, Result<Option<Credentials>, HandOverRenewError>> + Send + 'a>;

pub trait DeviceServiceHandoff: Send + Sync {
    fn adopt<'a>(
        &'a self,
        credentials: &'a Credentials,
        renew: Option<HandOverRenew<'a>>,
    ) -> BoxFuture<'a, ()>;
    fn forget(&self) -> BoxFuture<'_, ()>;
    fn machine_device(&self) -> BoxFuture<'_, MachineDeviceState>;
}

pub type AccountFetcher =
    Arc<dyn Fn(&str, &str) -> BoxFuture<'static, Result<String, String>> + Send + Sync>;
pub type HandoffConnector = Arc<
    dyn Fn() -> BoxFuture<'static, Result<Box<dyn HandoffClient>, LocalApiError>> + Send + Sync,
>;

impl HandoffClient for Box<dyn HandoffClient> {
    fn service_version(&self) -> &str {
        (**self).service_version()
    }
    fn status(&self) -> BoxFuture<'_, Result<Value, LocalApiError>> {
        (**self).status()
    }
    fn adopt(
        &self,
        credential: &HeldDeviceCredential,
    ) -> BoxFuture<'_, Result<Value, LocalApiError>> {
        (**self).adopt(credential)
    }
    fn forget(&self) -> BoxFuture<'_, Result<(), LocalApiError>> {
        (**self).forget()
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        (**self).close()
    }
}

pub struct CliDeviceServiceHandoff {
    pub api: String,
    pub state_dir: PathBuf,
    pub log: LineSink,
    pub connect: HandoffConnector,
    pub fetch_account: AccountFetcher,
}

impl CliDeviceServiceHandoff {
    pub fn for_state_dir(
        api: impl Into<String>,
        state_dir: PathBuf,
        version: &str,
        log: LineSink,
    ) -> Self {
        let semver = semver_of(version);
        let state_for_connect = state_dir.clone();
        let connect: HandoffConnector = Arc::new(move || {
            let dir = state_for_connect.clone();
            let ver = semver.clone();
            Box::pin(async move {
                let client =
                    connect_local_api(ConnectOptions::new(dir, ClientInfo::cli(ver))).await?;
                Ok(Box::new(client) as Box<dyn HandoffClient>)
            })
        });
        let fetch_account: AccountFetcher = Arc::new(|_api, _token| {
            Box::pin(async {
                maho_service_endpoints::refuse_if_local_only(
                    "omo-native/device-service-handoff.ts accountOf",
                )
                .map_err(|error| error.to_string())?;
                Err("the account read named no account".into())
            })
        });
        Self {
            api: api.into(),
            state_dir,
            log,
            connect,
            fetch_account,
        }
    }

    fn report(&self, what: &str, detail: &str) {
        (self.log)(&format!(
            "OmO device service: {what} did not complete ({detail})."
        ));
    }
}

impl DeviceServiceHandoff for CliDeviceServiceHandoff {
    fn adopt<'a>(
        &'a self,
        credentials: &'a Credentials,
        renew: Option<HandOverRenew<'a>>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if !device_service_endpoint_path(&self.state_dir).exists() {
                return;
            }
            // Only a sign-in that names no account needs its token, so only that one is renewed.
            let renewed: Option<Credentials> = if credentials.effective_account_id().is_none()
                && let Some(renew) = renew
            {
                match renew().await {
                    Ok(Some(credentials)) => Some(credentials),
                    Ok(None) => {
                        (self.log)(&not_handed_line("this device is no longer signed in"));
                        return;
                    }
                    Err(HandOverRenewError::Ended(message)) => {
                        (self.log)(&format!(
                            "OmO device service: this sign-in did not reach it: {message}"
                        ));
                        return;
                    }
                    Err(HandOverRenewError::Other(message)) => {
                        (self.log)(&not_handed_line(&message));
                        return;
                    }
                }
            } else {
                None
            };
            let credentials = renewed.as_ref().unwrap_or(credentials);
            let account = match credentials.effective_account_id() {
                Some(account) => account.to_owned(),
                None => match (self.fetch_account)(&self.api, &credentials.access_token).await {
                    Ok(account) if !account.is_empty() => account,
                    Ok(_) => {
                        (self.log)(&not_handed_line("the account read named no account"));
                        return;
                    }
                    Err(error) => {
                        (self.log)(&not_handed_line(&error));
                        return;
                    }
                },
            };
            let held = HeldDeviceCredential {
                device: credentials.device.clone(),
                signing_private_key: credentials.signing_private_key.clone(),
                sealing_private_key: credentials.sealing_private_key.clone(),
                account,
            };
            let connect = Arc::clone(&self.connect);
            // omo#14471 row 1: a connect failure is not flattened into "not running"; the typed
            // cause comes back through this channel and is logged as the remediation line.
            let sink = Arc::clone(&self.log);
            let on_failure: OnConnectFailure = Arc::new(move |cause, detail| {
                let reason = format!("{} ({}: {})", cause.phrase(), cause.code(), detail);
                sink(&not_handed_line(&reason));
            });
            if let Err(error) = hand_device_keys(
                &self.state_dir,
                move || connect(),
                &held,
                HandWhen::Always,
                Some(&self.log),
                Some(&on_failure),
            )
            .await
            {
                // omo#14471 row 10: a refused device.adopt or failed hand-off RPC reports the same
                // line, with the service's own reason and the step that clears it.
                (self.log)(&not_handed_line(&error.reason));
            }
        })
    }

    fn forget(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let connect = Arc::clone(&self.connect);
            if let Err(error) =
                forget_device_service(&self.state_dir, move || connect(), Some(&self.log)).await
            {
                self.report("forgetting this device", &error.reason);
            }
        })
    }

    fn machine_device(&self) -> BoxFuture<'_, MachineDeviceState> {
        Box::pin(async move {
            let endpoint = device_service_endpoint_path(&self.state_dir);
            if !endpoint.exists() {
                return MachineDeviceState::Absent;
            }
            let failure = Arc::new(std::sync::Mutex::new(None::<String>));
            let failure_sink = Arc::clone(&failure);
            let capture: LineSink = Arc::new(move |line: &str| {
                *failure_sink
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(line.to_owned());
            });
            let connect = Arc::clone(&self.connect);
            let service = connect_or_not_running(move || connect(), Some(&capture), None).await;
            let Some(service) = service else {
                let reason = failure
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                    .unwrap_or_else(|| {
                        "the device service endpoint is present but nothing answered".into()
                    });
                return MachineDeviceState::Unknown {
                    reason,
                    endpoint: Some(endpoint),
                };
            };
            let status = service.status().await;
            service.close().await;
            match status {
                Ok(status) => match status.get("device") {
                    None | Some(Value::Null) => MachineDeviceState::Absent,
                    Some(device) => MachineDeviceState::Held {
                        device: CredentialDevice {
                            id: device
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            name: device
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                        },
                    },
                },
                Err(error) => MachineDeviceState::Unknown {
                    reason: error.reason,
                    endpoint: None,
                },
            }
        })
    }
}
