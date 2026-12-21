//! omo `packages/account-core/src/machine-reconcile.ts`: the device fix-up after a sign-in
//! refresh (#13651). A device signed in before machine identity binds itself to this machine
//! once, and a label omo generated becomes the machine name once. The service's own device list
//! says whether either is still owed, so a later refresh sends nothing.
//!
//! The fix-up never fails, ends, revokes or replaces the sign-in. A `machine_exists` refusal is
//! logged once and remembered in a non-secret note, so later refreshes do not ask again until
//! [`MACHINE_EXISTS_RETRY_MS`] has passed.
//!
//! `AbortSignal` is a [`CancellationToken`]. Every request the caller supplies is expected to
//! stop on it; the one step that cannot be cancelled, the machine digest, is raced against it.
//! The token is also read before every step that sends, so a request that ignores it still ends
//! the fix-up at the next step. The clock is `now_ms`, never read here, so a test pins every
//! time-dependent decision.

use std::error::Error;
use std::fmt;
use std::fs;
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::Poll;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ed25519_dalek::pkcs8::DecodePrivateKey;
use ed25519_dalek::{Signer, SigningKey};
use memory_core::sync::contract_version::sync_request_headers;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::device_name::is_generated_device_name;
use crate::protocol::{ApiRefusal, Credentials};

/// The first line of the bytes a held-device binding signs (omo-service contract
/// `MACHINE_BIND_CONTEXT`).
const MACHINE_BIND_CONTEXT: &str = "omo-machine-bind-v1";

/// The longest a refresh's caller waits for the post-refresh device fix-up before it gets its
/// token anyway.
pub const DEVICE_FIXUP_BUDGET_MS: u64 = 5_000;

/// How long a `machine_exists` refusal for one device and digest holds before a later refresh
/// asks again. A float because the note's `at` is a JSON number, compared as zod's `z.number()`.
pub const MACHINE_EXISTS_RETRY_MS: f64 = 7.0 * 24.0 * 60.0 * 60.0 * 1000.0;

/// What any caller-supplied step fails with; the fix-up only reads its message and, for the
/// service's own refusals, downcasts to [`ApiRefusal`].
pub type BoxError = Box<dyn Error + Send + Sync>;

/// The service's JSON answer to one request (`null` for a 204), or why it never came.
pub type ServiceFuture = Pin<Box<dyn Future<Output = Result<Value, BoxError>> + Send>>;

/// A step that answers with a string or nothing (the machine digest, the account of a token).
pub type TextFuture = Pin<Box<dyn Future<Output = Result<Option<String>, BoxError>> + Send>>;

pub type UnitFuture = Pin<Box<dyn Future<Output = Result<(), BoxError>> + Send>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Put,
    Patch,
    Delete,
}

impl Method {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

/// `request(path, init)`: one service call with its method, headers and JSON body.
#[derive(Clone, PartialEq, Eq)]
pub struct ServiceRequest {
    pub method: Method,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

/// A request carries the bearer and the signed bind, so only its header names are printed.
impl fmt::Debug for ServiceRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.headers.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("ServiceRequest")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("headers", &names)
            .field("has_body", &self.body.is_some())
            .finish()
    }
}

/// This machine as the service should know it: its hardware digest (`None` when none can be
/// read) and its name.
pub struct MachineIdentity {
    pub digest: Box<dyn Fn() -> TextFuture + Send + Sync>,
    pub name: Box<dyn Fn() -> String + Send + Sync>,
    /// The fix-up's overall budget; [`DEVICE_FIXUP_BUDGET_MS`] when absent.
    pub budget_ms: Option<u64>,
}

impl MachineIdentity {
    pub fn fixup_budget_ms(&self) -> u64 {
        self.budget_ms.unwrap_or(DEVICE_FIXUP_BUDGET_MS)
    }
}

pub struct ReconcileOptions<'a> {
    pub api: &'a str,
    pub credentials: &'a Credentials,
    pub machine: &'a MachineIdentity,
    pub now_ms: i64,
    pub request: &'a (dyn Fn(ServiceRequest) -> ServiceFuture + Send + Sync),
    pub account_of: &'a (dyn Fn(String) -> TextFuture + Send + Sync),
    /// Records the new name in the stored credential after the service accepted it.
    pub renamed: &'a (dyn Fn(String) -> UnitFuture + Send + Sync),
    pub refusal_path: &'a Path,
    pub log: &'a (dyn Fn(&str) + Send + Sync),
    /// The fix-up budget: every request is expected to stop on it, and the uncancellable steps
    /// are raced against it.
    pub signal: &'a CancellationToken,
}

/// Where a `machine_exists` refusal is remembered: a non-secret note beside the account's
/// signed-out marker.
pub fn machine_refusal_path(home: &str, credential: &str) -> PathBuf {
    crate::account_home::omo_home_in(home)
        .join("account-state")
        .join(format!("{credential}.machine-exists.json"))
}

/// The note holds a hash, so neither the device id nor the hardware digest is written in the
/// clear.
fn refusal_key(device_id: &str, digest: &str) -> String {
    Sha256::digest(format!("{device_id}\n{digest}").as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Settles as `work` does, or with `None` once `signal` aborts, so a step that cannot be
/// cancelled is never waited past it.
async fn bounded<T>(work: impl Future<Output = T>, signal: &CancellationToken) -> Option<T> {
    if signal.is_cancelled() {
        return None;
    }
    let mut work = std::pin::pin!(work);
    let mut cancelled = std::pin::pin!(signal.cancelled());
    std::future::poll_fn(move |context| {
        if cancelled.as_mut().poll(context).is_ready() {
            return Poll::Ready(None);
        }
        work.as_mut().poll(context).map(Some)
    })
    .await
}

fn log_unless_aborted(options: &ReconcileOptions<'_>, line: &str) {
    if !options.signal.is_cancelled() {
        (options.log)(line);
    }
}

/// JavaScript `encodeURIComponent`: keeps `A-Z a-z 0-9 - _ . ! ~ * ' ( )` and percent-encodes
/// every other UTF-8 byte.
pub(crate) fn encode_uri_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

pub(crate) fn create_private_dir(directory: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory)
}

pub(crate) fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(bytes)
}

/// The file a write is staged in before it is renamed over `path`: one per process and thread,
/// so two writers of one file never share a staging file. Public only so that a test can put an
/// obstacle where the write will stage.
#[doc(hidden)]
pub fn staging_path(path: &Path) -> PathBuf {
    let thread: String = format!("{:?}", std::thread::current().id())
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    let mut staging = path.as_os_str().to_owned();
    staging.push(format!(".{}.{thread}.tmp", std::process::id()));
    PathBuf::from(staging)
}

/// A failed write leaves no staging file behind; a staging path that is not a file is left alone.
pub(crate) fn discard_staging(staging: &Path) {
    let _ = fs::remove_file(staging);
}

#[derive(Serialize)]
struct RefusalNote<'a> {
    key: &'a str,
    at: i64,
}

/// A missing, unreadable or malformed note, or one for another device or digest, never holds
/// the bind back.
fn refused_recently(path: &Path, key: &str, now_ms: i64) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(note) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    let (Some(noted_key), Some(at)) = (
        note.get("key").and_then(Value::as_str),
        note.get("at").and_then(Value::as_f64),
    ) else {
        return false;
    };
    noted_key == key && (now_ms as f64 - at) < MACHINE_EXISTS_RETRY_MS
}

/// The note only lands while the fix-up still runs; a budget that ran out meanwhile leaves no
/// file behind.
fn remember_refusal(
    path: &Path,
    key: &str,
    now_ms: i64,
    signal: &CancellationToken,
) -> std::io::Result<()> {
    if signal.is_cancelled() {
        return Ok(());
    }
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        create_private_dir(parent)?;
    }
    let staging = staging_path(path);
    let note =
        serde_json::to_string(&RefusalNote { key, at: now_ms }).map_err(std::io::Error::other)?;
    write_private_file(&staging, note.as_bytes()).inspect_err(|_| discard_staging(&staging))?;
    if signal.is_cancelled() {
        discard_staging(&staging);
        return Ok(());
    }
    fs::rename(&staging, path).inspect_err(|_| discard_staging(&staging))
}

/// This device's own row of `GET /v1/devices` as `ownDeviceSchema` reads it: nonempty `id` and
/// `name`, `revokedAt` present as a string or null, and `current`/`machineBound` absent or a
/// boolean.
struct OwnDevice {
    id: String,
    name: String,
    revoked: bool,
    current: Option<bool>,
    machine_bound: Option<bool>,
}

fn own_device(row: &Value) -> Option<OwnDevice> {
    let object = row.as_object()?;
    let nonempty = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let flag = |key: &str| match object.get(key) {
        None => Some(None),
        Some(Value::Bool(value)) => Some(Some(*value)),
        Some(_) => None,
    };
    let revoked = match object.get("revokedAt")? {
        Value::Null => false,
        Value::String(_) => true,
        _ => return None,
    };
    Some(OwnDevice {
        id: nonempty("id")?,
        name: nonempty("name")?,
        revoked,
        current: flag("current")?,
        machine_bound: flag("machineBound")?,
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BindBody<'a> {
    machine_digest: &'a str,
    issued_at: i64,
    signature: &'a str,
}

/// `sign(null, bytes, createPrivateKey({ key: base64 DER, format: "der", type: "pkcs8" }))`,
/// base64url without padding.
fn sign_bind(signing_private_key: &str, message: &[u8]) -> Result<String, BoxError> {
    let der = STANDARD
        .decode(signing_private_key)
        .map_err(|error| format!("the stored signing key is not base64 ({error})"))?;
    let key = SigningKey::from_pkcs8_der(&der).map_err(|error| {
        format!("the stored signing key is not an Ed25519 PKCS#8 key ({error})")
    })?;
    Ok(URL_SAFE_NO_PAD.encode(key.sign(message).to_bytes()))
}

fn json_headers(auth: &[(String, String)]) -> Vec<(String, String)> {
    let mut headers = auth.to_vec();
    headers.push(("content-type".to_owned(), "application/json".to_owned()));
    headers
}

/// After a refresh (#13651): a device signed in before machine identity binds itself to this
/// machine once, and a label omo generated becomes the machine name once. The service's own
/// device list says whether either is still owed, so a later refresh sends nothing. Never ends,
/// revokes or replaces the sign-in. Once the signal aborts (the fix-up budget ran out) it
/// stops before the next step that sends, writes or logs, whatever the caller's request does
/// with the token.
pub async fn reconcile_device(options: ReconcileOptions<'_>) {
    let signal = options.signal;
    if signal.is_cancelled() {
        return;
    }
    let auth = sync_request_headers(&options.credentials.grant.token.access_token);
    let listed = (options.request)(ServiceRequest {
        method: Method::Get,
        path: "/v1/devices".to_owned(),
        headers: auth.clone(),
        body: None,
    })
    .await;
    if signal.is_cancelled() {
        return;
    }
    let reply = match listed {
        Ok(reply) => reply,
        Err(error) => {
            log_unless_aborted(
                &options,
                &format!(
                    "omo: could not read this device's registration after a sign-in refresh ({error})."
                ),
            );
            return;
        }
    };
    let Some(devices) = reply.get("devices").and_then(Value::as_array) else {
        log_unless_aborted(
            &options,
            "omo: the account's device list could not be read after a sign-in refresh.",
        );
        return;
    };
    // Only this device's row matters; an odd row of another device never blocks the fix-up.
    let device_id = options.credentials.grant.device.id.as_str();
    let row = devices
        .iter()
        .find(|device| device.get("id").and_then(Value::as_str) == Some(device_id));
    let Some(own) = row.and_then(own_device) else {
        log_unless_aborted(
            &options,
            "omo: this device's entry in the account's device list could not be read after a sign-in refresh.",
        );
        return;
    };
    if own.revoked || own.current == Some(false) {
        return;
    }
    // A service that does not report machineBound predates the binding route; nothing is sent to it.
    if own.machine_bound == Some(false) {
        bind_once(&options, &auth).await;
    }
    if signal.is_cancelled() {
        return;
    }
    let name = (options.machine.name)();
    if !is_generated_device_name(&own.name) || own.name == name {
        return;
    }
    let rename = async {
        (options.request)(ServiceRequest {
            method: Method::Patch,
            path: format!("/v1/devices/{}", encode_uri_component(&own.id)),
            headers: json_headers(&auth),
            body: Some(serde_json::json!({ "name": name }).to_string()),
        })
        .await?;
        if !signal.is_cancelled() {
            (options.renamed)(name.clone()).await?;
        }
        Ok::<(), BoxError>(())
    }
    .await;
    if let Err(error) = rename {
        log_unless_aborted(
            &options,
            &format!("omo: could not rename this device to this computer's name ({error})."),
        );
    }
}

async fn bind_once(options: &ReconcileOptions<'_>, auth: &[(String, String)]) {
    if let Err(error) = try_bind(options, auth).await {
        log_unless_aborted(
            options,
            &format!(
                "omo: could not bind this device to this computer ({error}); the next sign-in refresh retries."
            ),
        );
    }
}

async fn try_bind(
    options: &ReconcileOptions<'_>,
    auth: &[(String, String)],
) -> Result<(), BoxError> {
    let signal = options.signal;
    let credentials = options.credentials;
    if signal.is_cancelled() {
        return Ok(());
    }
    let Some(digest) = bounded((options.machine.digest)(), signal).await else {
        return Ok(());
    };
    let Some(machine_digest) = digest? else {
        return Ok(());
    };
    if signal.is_cancelled() {
        return Ok(());
    }
    let device_id = credentials.grant.device.id.as_str();
    let key = refusal_key(device_id, &machine_digest);
    if refused_recently(options.refusal_path, &key, options.now_ms) {
        return Ok(());
    }
    let known_account = credentials.account_id.clone().or_else(|| {
        credentials
            .grant
            .owner
            .as_ref()
            .map(|owner| owner.account_id.clone())
    });
    let account_id = match known_account {
        Some(account_id) => account_id,
        None => (options.account_of)(credentials.grant.token.access_token.clone())
            .await?
            .ok_or("the service named no account for this sign-in")?,
    };
    if signal.is_cancelled() {
        return Ok(());
    }
    let issued_at = options.now_ms.div_euclid(1000);
    let signed = [
        MACHINE_BIND_CONTEXT,
        options.api,
        account_id.as_str(),
        device_id,
        machine_digest.as_str(),
        issued_at.to_string().as_str(),
    ]
    .join("\n");
    let signature = sign_bind(&credentials.signing_private_key, signed.as_bytes())?;
    let body = serde_json::to_string(&BindBody {
        machine_digest: &machine_digest,
        issued_at,
        signature: &signature,
    })?;
    let bound = (options.request)(ServiceRequest {
        method: Method::Put,
        path: "/v1/devices/current/machine".to_owned(),
        headers: json_headers(auth),
        body: Some(body),
    })
    .await;
    let Err(error) = bound else {
        return Ok(());
    };
    let machine_exists = error
        .downcast_ref::<ApiRefusal>()
        .is_some_and(|refusal| refusal.code.as_str() == "machine_exists");
    if !machine_exists {
        return Err(error);
    }
    log_unless_aborted(
        options,
        "omo: another OmO device already holds this computer, so this sign-in was left as it is. Remove the duplicate device on the Devices page of your OmO account.",
    );
    if signal.is_cancelled() {
        return Ok(());
    }
    if let Err(cause) = remember_refusal(options.refusal_path, &key, options.now_ms, signal) {
        log_unless_aborted(
            options,
            &format!("omo: could not remember that refusal ({cause})."),
        );
    }
    Ok(())
}
