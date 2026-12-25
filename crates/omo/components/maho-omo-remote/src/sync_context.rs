//! What `mhc sync enable` and `mhc sync disable` run against: this device's sign-in (the account
//! and its service device id), its device keyring, its trust pins and the account service's HTTP
//! routes, or the reason one of them cannot be had.
//! Source: packages/omo-native/sync-context.ts (`signedInSyncContext`), narrowed to what the
//! switch verbs read: no pairing ceremony, no credential refresh, no terminal surface.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use memory_core::sync::account::{
    device_keyring::device_keyring_from_material,
    http::{AccountHttp, create_account_http},
};
use memory_core::sync::engine::adapters::http_transport::{
    HttpClient, HttpRequest, HttpResponse, HttpTransportOptions, StreamResponse,
};
use memory_core::sync::engine::error::EngineError;
use memory_core::sync::engine::ports::PortFuture;
use memory_core::sync::keyring_port::{DeviceKeyMaterial, DeviceKeyring, DeviceKeyringImpl};

use crate::account_store::{AccountCredentialStore, Credentials};

pub type SyncEnv = std::collections::BTreeMap<String, String>;

/// This device's sign-in, as the sync verbs need it.
pub struct SyncContext {
    pub account: String,
    pub service_device_id: String,
    pub service_origin: String,
    pub keyring: Rc<dyn DeviceKeyring>,
    pub pin_dir: PathBuf,
    pub http: HttpTransportOptions,
    /// The sign-in this verb started with (#13138): each pin write and switch call first checks
    /// that it is still the stored one. `None` runs unfenced (tests).
    pub fence: Option<SignInFence>,
}

impl SyncContext {
    pub fn account_http(&self) -> AccountHttp {
        create_account_http(self.http.clone())
    }

    /// Refuses the next effect when another sign-in replaced the one this verb started with.
    pub async fn hold_sign_in(&self) -> Result<(), String> {
        match &self.fence {
            Some(fence) => fence.hold().await,
            None => Ok(()),
        }
    }
}

/// The sign-in a switch verb started with, and the store it is re-read from before each effect.
pub struct SignInFence {
    sign_in: crate::sync_sign_in::SyncSignIn,
    store: Box<dyn AccountCredentialStore>,
}

impl SignInFence {
    /// Captures the stored sign-in now, before anything of it is read or used.
    pub async fn capture(store: Box<dyn AccountCredentialStore>) -> Self {
        let sign_in = crate::sync_sign_in::SyncSignIn::capture(store.as_ref()).await;
        Self { sign_in, store }
    }

    /// `Ok` while the stored sign-in is still the captured one (a refreshed token included).
    pub async fn hold(&self) -> Result<(), String> {
        let check = self.sign_in.check(self.store.as_ref()).await;
        match check.refusal() {
            None => Ok(()),
            Some(reason) => Err(format!(
                "mhc sync: stopped because the sign-in changed while it ran ({reason}). Run the command again."
            )),
        }
    }
}

/// Where the per-account trust pins live, beside the memory repositories.
pub fn pin_dir(env: &SyncEnv, cwd: &Path) -> PathBuf {
    memory_core::sync::pin_dir::sync_pin_dir(memory_core::identity::layout::resolve_memory_root(
        env, cwd,
    ))
}

/// Base64 (the stored form) to the base64url the sync format states keys in.
fn base64url_of(value: &str) -> Option<String> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(value)
        .ok()?;
    Some(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

fn keyring_of(credentials: &Credentials) -> Result<DeviceKeyringImpl, String> {
    let signing = base64url_of(&credentials.signing_private_key)
        .ok_or("mhc sync: this device's signing key is unreadable")?;
    let sealing = base64url_of(&credentials.sealing_private_key)
        .ok_or("mhc sync: this device's sealing key is unreadable")?;
    device_keyring_from_material(&DeviceKeyMaterial {
        signing_private_pkcs8: signing,
        sealing_private_pkcs8: sealing,
    })
    .map_err(|error| format!("mhc sync: this device's key material is unusable ({error})"))
}

/// The signed-in sync context against `service_origin` (the origin the stored sign-in is keyed by),
/// or the product text saying why it cannot be built: a local-only process, not signed in, or an
/// unreadable stored sign-in.
pub async fn signed_in_sync_context(
    store: &dyn AccountCredentialStore,
    client: Rc<dyn HttpClient>,
    service_origin: &str,
    env: &SyncEnv,
    cwd: &Path,
) -> Result<SyncContext, String> {
    maho_service_endpoints::refuse_if_local_only("memory.sync")
        .map_err(|refused| refused.to_string())?;
    let service_origin = service_origin.to_owned();
    let credentials = match store.read().await {
        Ok(Some(credentials)) => credentials,
        Ok(None) => return Err("Not signed in. Run `mhc login` first.".to_owned()),
        Err(error) => return Err(error.message().to_owned()),
    };
    let account = credentials
        .effective_account_id()
        .map(str::to_owned)
        .ok_or("Not signed in to an account. Run `mhc login` first.")?;
    let keyring = keyring_of(&credentials)?;
    let token = credentials.access_token.clone();
    Ok(SyncContext {
        account,
        service_device_id: credentials.device.id.clone(),
        http: HttpTransportOptions {
            base_url: service_origin.clone(),
            token: Rc::new(move || {
                let token = token.clone();
                Box::pin(async move { Ok(token) })
            }),
            client,
        },
        service_origin,
        keyring: Rc::new(keyring),
        pin_dir: pin_dir(env, cwd),
        fence: None,
    })
}

/// The account service over reqwest: no redirects (the bearer token must not follow one) and a
/// bounded request. Built only in a process that may reach the network.
pub struct ReqwestSyncClient {
    client: reqwest::Client,
}

impl ReqwestSyncClient {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            client: maho_support::http::client_builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .map_err(|error| format!("mhc sync: no HTTP client ({error})"))?,
        })
    }
}

fn transport_error(error: reqwest::Error) -> EngineError {
    EngineError::Other(error.to_string())
}

impl HttpClient for ReqwestSyncClient {
    fn send(&self, request: HttpRequest) -> PortFuture<'_, HttpResponse> {
        Box::pin(async move {
            let method = reqwest::Method::from_bytes(request.method.as_bytes())
                .map_err(|error| EngineError::Other(error.to_string()))?;
            let mut builder = self.client.request(method, request.url);
            for (key, value) in request.headers {
                builder = builder.header(key, value);
            }
            if let Some(body) = request.body {
                builder = builder.body(body);
            }
            let response = builder.send().await.map_err(transport_error)?;
            let status = response.status().as_u16();
            let body = response.bytes().await.map_err(transport_error)?.to_vec();
            Ok(HttpResponse { status, body })
        })
    }

    fn open_stream(&self, _request: HttpRequest) -> PortFuture<'_, StreamResponse> {
        Box::pin(async { Err(EngineError::Network) })
    }
}
