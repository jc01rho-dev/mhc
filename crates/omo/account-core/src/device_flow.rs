//! omo `packages/account-core/src/device-flow.ts`: the device-code sign-in. It mints a code, shows the person where to
//! approve it, polls the service with this device's public keys until the approval arrives, and stores the grant
//! with the private halves. A `machine_exists` refusal goes to the replace decision (#14032) the caller supplies.

use std::fmt;
use std::sync::Arc;

use chrono::DateTime;
use futures::FutureExt;
use futures::future::{BoxFuture, Either, select};
use memory_core::sync::contract_version::sync_request_headers;
use serde_json::{Value, json};
use url::Url;

use crate::device_keys::{DeviceKeys, generate_device_keys};
use crate::login_session::{
    AbortSignal, ApiCall, ChooseDevice, First, LoginError, LoginSession, MACHINE_EXISTS,
    abortable_sleep, aborted, credentials_of, invalid_response, system_now_ms, throw_if_aborted,
};
use crate::protocol::{
    ApiRefusal, Credentials, DeviceCode, DeviceTokenGrant, MachineDevice, Platform, SignInError,
    json_request,
};
use crate::service_session::encode_uri_component;
use crate::terminal_text::terminal_text;

const REPLACE_UNSUPPORTED: &str = "This OmO service can't replace a computer's earlier device yet. Remove that device on the Devices page of your OmO account, then run omo login again.";
const REPLACE_MISMATCH: &str = "The device chosen on the approval page is not this computer's earlier device, so nothing was replaced or saved. Run omo login again to start over, and choose this computer's device when replacing.";

/// What the person needs to approve the sign-in; the device code itself is never shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayCode {
    pub verification_uri: String,
    pub user_code: String,
    pub matching_code: String,
    /// When the code stops working (ISO 8601), as the service minted it.
    pub expires_at: String,
}

/// Why a device sign-in stopped: callers branch on the code, never on the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceSignInRefusalCode {
    ApprovalDenied,
    ApprovalExpired,
    DeviceLimit,
    ReplaceUnsupported,
    ReplaceMismatch,
}

impl DeviceSignInRefusalCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ApprovalDenied => "approval_denied",
            Self::ApprovalExpired => "approval_expired",
            Self::DeviceLimit => "device_limit",
            Self::ReplaceUnsupported => "replace_unsupported",
            Self::ReplaceMismatch => "replace_mismatch",
        }
    }
}

/// `DeviceSignInRefused`: a sign-in that stopped for a typed reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceSignInRefused {
    pub code: DeviceSignInRefusalCode,
    pub message: String,
}

impl DeviceSignInRefused {
    pub fn new(code: DeviceSignInRefusalCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for DeviceSignInRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DeviceSignInRefused {}

pub type ShowCode = Arc<dyn Fn(&DisplayCode) + Send + Sync>;
pub type ReplaceDevice =
    Arc<dyn Fn(&MachineDevice) -> BoxFuture<'static, Result<bool, LoginError>> + Send + Sync>;
pub type Now = Arc<dyn Fn() -> i64 + Send + Sync>;
pub type Sleep = Arc<dyn Fn(u64) -> BoxFuture<'static, Result<(), LoginError>> + Send + Sync>;

#[derive(Clone)]
pub struct DeviceLoginOptions {
    pub name: String,
    pub platform: Platform,
    pub show: ShowCode,
    pub choose_device: ChooseDevice,
    /// #14032: asked once when the service answers `machine_exists`, with the earlier device it names. True starts
    /// a new device code that asks the service to replace that device; false (or no callback) keeps the refusal.
    pub replace_device: Option<ReplaceDevice>,
    /// A replacement already agreed on another route (the browser sign-in's `machine_exists`): start with it.
    pub replacing: Option<MachineDevice>,
    /// This machine's hardware digest (#6503), sent only when the service advertises machine identity.
    pub machine_digest: Option<String>,
    /// dori-web#3868: a device code the caller already minted with its own token. This sign-in only polls it: it
    /// mints none, skips the replace prompt, and a `machine_exists` refusal is returned unchanged. The value is the
    /// parsed code and carries no token, so the caller's token never reaches this flow.
    pub minted: Option<DeviceCode>,
    pub now: Option<Now>,
    pub sleep: Option<Sleep>,
}

/// What a finished device sign-in reports: the earlier device the service signed out when this one replaced it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceLoginResult {
    pub replaced_device_id: Option<String>,
}

pub async fn login_device<S: LoginSession>(
    session: &S,
    options: &DeviceLoginOptions,
) -> Result<DeviceLoginResult, LoginError> {
    session.ready().await?;
    let keys = generate_device_keys()?;
    // dori-web#3868: a code the caller minted is only polled. It mints no replacement, and a `machine_exists`
    // refusal is returned unchanged instead of prompting to replace with a newly minted code.
    if options.minted.is_some() {
        return authorize_device(session, options, &keys, None).await;
    }
    if let Some(existing) = &options.replacing {
        return replace_earlier_device(session, options, &keys, existing).await;
    }
    let error = match authorize_device(session, options, &keys, None).await {
        Ok(result) => return Ok(result),
        Err(error) => error,
    };
    // #6503: this machine already has its device. Never retried as is, never a reason to remove or inherit that
    // device here: only the service replaces it, after the person approves the replacement on its page (#14032).
    let existing = error
        .downcast_ref::<ApiRefusal>()
        .filter(|refusal| refusal.code.as_str() == MACHINE_EXISTS)
        .map(ApiRefusal::machine_device);
    let (Some(existing), Some(replace)) = (existing, &options.replace_device) else {
        return Err(error);
    };
    if !replace(&existing).await? {
        return Err(error);
    }
    replace_earlier_device(session, options, &keys, &existing).await
}

async fn replace_earlier_device<S: LoginSession>(
    session: &S,
    options: &DeviceLoginOptions,
    keys: &DeviceKeys,
    existing: &MachineDevice,
) -> Result<DeviceLoginResult, LoginError> {
    let error = match authorize_device(session, options, keys, Some(existing)).await {
        Ok(result) => return Ok(result),
        Err(error) => error,
    };
    // An older service ignores `replace` and refuses the same way again.
    let machine_exists = error
        .downcast_ref::<ApiRefusal>()
        .is_some_and(|refusal| refusal.code.as_str() == MACHINE_EXISTS);
    if machine_exists {
        return Err(refused(
            DeviceSignInRefusalCode::ReplaceUnsupported,
            REPLACE_UNSUPPORTED,
        ));
    }
    Err(error)
}

/// #14190: the service links the device when it grants the token, before anything is stored here. A grant this
/// computer cannot store would otherwise leave a device nobody can use, and the next sign-in would meet
/// `machine_exists`. Best-effort unlink with the new grant's own bearer; either outcome then reports the store
/// failure, so the person fixes the credential store rather than leaving an orphaned device.
async fn save_or_unlink<S: LoginSession>(
    session: &S,
    credentials: &Credentials,
) -> Result<(), LoginError> {
    if let Err(error) = session.save(credentials).await {
        let reason = error.to_string();
        let device_id = &credentials.grant.device.id;
        let name = terminal_text(&credentials.grant.device.name);
        let access_token = &credentials.grant.token.access_token;
        let target = format!("/v1/devices/{}", encode_uri_component(device_id));
        let headers = sync_request_headers(access_token);
        let unlinked = session
            .request(&target, &ApiCall::Delete { headers })
            .await
            .is_ok();
        let message = if unlinked {
            format!(
                "The sign-in could not be stored on this computer ({reason}). The new device was unlinked, so nothing is left linked; fix the credential store and run omo login again."
            )
        } else {
            format!(
                "The sign-in could not be stored on this computer ({reason}), and unlinking the new device \"{name}\" failed. Remove it on the Devices page of your OmO account, then run omo login again."
            )
        };
        return Err(Box::new(SignInError::new(message, false)));
    }
    Ok(())
}

async fn authorize_device<S: LoginSession>(
    session: &S,
    options: &DeviceLoginOptions,
    keys: &DeviceKeys,
    replace: Option<&MachineDevice>,
) -> Result<DeviceLoginResult, LoginError> {
    let minted = if let Some(minted) = options.minted.as_ref() {
        // dori-web#3868: the caller already minted this code; polling it records the caller's device as starter.
        minted
            .clone()
            .normalized()
            .map_err(|_| invalid_response())?
    } else {
        let mut mint =
            json!({ "client": { "name": options.name, "platform": options.platform.as_str() } });
        if let Some(existing) = replace {
            mint["replace"] = replace_target(existing);
        }
        let reply = session
            .request("/v1/device/code", &ApiCall::Post(json_request(&mint)))
            .await?;
        parse_device_code(reply)?
    };
    ensure_safe_verification_uri(&minted.verification_uri)?;
    (options.show)(&DisplayCode {
        verification_uri: minted.verification_uri.clone(),
        user_code: minted.user_code.clone(),
        matching_code: minted.matching_code.clone(),
        expires_at: minted.expires_at.clone(),
    });
    poll_for_grant(session, options, keys, &minted).await
}

fn replace_target(existing: &MachineDevice) -> Value {
    match &existing.device_id {
        Some(device_id) => json!({ "deviceId": device_id }),
        None => json!({}),
    }
}

fn ensure_safe_verification_uri(uri: &str) -> Result<(), LoginError> {
    let safe = Url::parse(uri).is_ok_and(|uri| {
        uri.scheme() == "https"
            || (uri.scheme() == "http"
                && uri.host_str() == Some("127.0.0.1")
                && uri.port().is_some())
    });
    if safe {
        Ok(())
    } else {
        Err(Box::new(SignInError::new(
            "The service returned an unsafe verification URL.",
            false,
        )))
    }
}

async fn poll_for_grant<S: LoginSession>(
    session: &S,
    options: &DeviceLoginOptions,
    keys: &DeviceKeys,
    minted: &DeviceCode,
) -> Result<DeviceLoginResult, LoginError> {
    let signal = session.signal();
    let expires_at = DateTime::parse_from_rfc3339(&minted.expires_at)
        .map_err(|_| invalid_response())?
        .timestamp_millis();
    let mut interval = i64::from(minted.interval_seconds) * 1000;
    while now_ms(options) < expires_at {
        let wait = interval.min(expires_at - now_ms(options));
        pause(options, signal.as_ref(), wait).await?;
        throw_if_aborted(signal.as_ref())?;
        if now_ms(options) >= expires_at {
            break;
        }
        let error = match request_grant(session, options, keys, minted, signal.as_ref()).await {
            Ok(result) => return Ok(result),
            Err(error) => error,
        };
        let Some(refusal) = error.downcast_ref::<ApiRefusal>() else {
            return Err(error);
        };
        let code = refusal.code.as_str();
        if code == MACHINE_EXISTS {
            return Err(error);
        }
        if refusal.status == 400 && code == "authorization_pending" {
            continue;
        }
        if refusal.status == 400 && code == "slow_down" {
            interval += 5000;
            continue;
        }
        if refusal.status == 429 {
            interval = refusal.retry_delay(now_ms(options), (interval + 5000).min(60_000));
            continue;
        }
        if refusal.detail.is_some() {
            if session
                .remove_for_limit(refusal, &options.choose_device)
                .await?
            {
                continue;
            }
            return Err(refused(
                DeviceSignInRefusalCode::DeviceLimit,
                "Sign-in cancelled. No device was removed.",
            ));
        }
        if refusal.replace_mismatch() {
            return Err(refused(
                DeviceSignInRefusalCode::ReplaceMismatch,
                REPLACE_MISMATCH,
            ));
        }
        if matches!(code, "access_denied" | "expired_token" | "invalid_grant") {
            let reason = if code == "access_denied" {
                DeviceSignInRefusalCode::ApprovalDenied
            } else {
                DeviceSignInRefusalCode::ApprovalExpired
            };
            return Err(refused(
                reason,
                "Device sign-in was denied or expired. Run omo login again for a new code.",
            ));
        }
        return Err(error);
    }
    Err(refused(
        DeviceSignInRefusalCode::ApprovalExpired,
        "Device sign-in expired. Run omo login again for a new code.",
    ))
}

async fn request_grant<S: LoginSession>(
    session: &S,
    options: &DeviceLoginOptions,
    keys: &DeviceKeys,
    minted: &DeviceCode,
    signal: Option<&AbortSignal>,
) -> Result<DeviceLoginResult, LoginError> {
    throw_if_aborted(signal)?;
    let mut body = json!({
        "deviceCode": minted.device_code,
        "signingKey": keys.public.signing_key,
        "sealingKey": keys.public.sealing_key,
    });
    if let Some(digest) = &options.machine_digest {
        body["machineDigest"] = json!(digest);
    }
    let reply = session
        .exchange("/v1/device/token", &ApiCall::Post(json_request(&body)))
        .await?;
    let DeviceTokenGrant {
        grant,
        replaced_device_id,
    } = parse_device_token_grant(reply)?;
    let credentials = credentials_of(grant, keys);
    save_or_unlink(session, &credentials).await?;
    Ok(DeviceLoginResult { replaced_device_id })
}

fn parse_device_code(reply: Value) -> Result<DeviceCode, LoginError> {
    let code: DeviceCode = serde_json::from_value(reply).map_err(|_| invalid_response())?;
    code.normalized().map_err(|_| invalid_response())
}

fn parse_device_token_grant(reply: Value) -> Result<DeviceTokenGrant, LoginError> {
    let grant: DeviceTokenGrant = serde_json::from_value(reply).map_err(|_| invalid_response())?;
    grant.validate().map_err(|_| invalid_response())?;
    Ok(grant)
}

fn refused(code: DeviceSignInRefusalCode, message: &str) -> LoginError {
    Box::new(DeviceSignInRefused::new(code, message))
}

fn now_ms(options: &DeviceLoginOptions) -> i64 {
    options.now.as_ref().map_or_else(system_now_ms, |now| now())
}

async fn pause(
    options: &DeviceLoginOptions,
    signal: Option<&AbortSignal>,
    ms: i64,
) -> Result<(), LoginError> {
    let ms = u64::try_from(ms).unwrap_or(0);
    match (&options.sleep, signal) {
        // An injected sleep still has to end on an abort: waiting it out would delay the cancel by up to the
        // whole code lifetime, and the default path already ends at once.
        (Some(sleep), Some(signal)) => {
            let sleeping = sleep(ms);
            let aborted = abort_on(signal.clone()).boxed();
            match select(sleeping, aborted).await {
                Either::Left((result, _)) => result,
                Either::Right((result, _)) => result,
            }
        }
        (Some(sleep), None) => sleep(ms).await,
        (None, _) => abortable_sleep(ms, signal.cloned()).await,
    }
}

/// Resolves as soon as the signal is raised, so a wait can be raced against it.
async fn abort_on(signal: AbortSignal) -> Result<(), LoginError> {
    let (first, receiver) = First::<()>::new();
    let registration = signal.on_abort(move || first.settle(()));
    let _registration = registration;
    throw_if_aborted(Some(&signal))?;
    let _ = receiver.await;
    Err(aborted())
}
