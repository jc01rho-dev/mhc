//! Port of senpi packages/ai/src/auth/oauth/google-per-user-quota.ts.
//!
//! Google per-user quota sign-in (Google AI Ultra plan): Google OAuth for the host app's own
//! "Desktop app" client with a loopback redirect, PKCE, `state` and `nonce`, and DPoP (RFC 9449).
//! Google binds the refresh token to a P-256 key pair created at sign-in, so every token-endpoint
//! call carries a proof signed with that key. Model calls use the access token as a plain Bearer
//! token.
//!
//! Tokens and the DPoP private key live only in the injected `SecretStore` (the OS keyring). The
//! credential the app persists carries non-secret metadata plus opaque `keyring:` handles whose
//! fingerprint changes with each token, so the generic refresh bookkeeping still sees a new token
//! after every refresh.
//!
//! senpi ships no client: Google approves each app's client separately and forbids reusing another
//! app's.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use crate::auth::oauth::callback_server::{
    CallbackOrManual, Complete, CompletionFuture, OAuthCallbackServerOptions,
    start_oauth_callback_server, wait_for_callback_or_manual_input,
};
use crate::auth::oauth::google_per_user_quota_token::{DpopKey, TokenClient};
use crate::auth::oauth::pkce::generate_pkce;
use crate::auth::oauth::transport::OAuthTransport;
use crate::auth::secret_store::SecretStore;
use crate::auth::types::{
    AuthEvent, AuthInfoLink, LogoutOptions, ModelAuth, OAuthAuth, OAuthCredential,
    OAuthRevocationResult, ProviderAuthInteraction,
};
use crate::types::ProviderHeaders;
use crate::utils::abort::AbortSignal;
use crate::utils::oauth_refresh_error::{
    OAuthReauthorizationRequiredError, OAuthTokenEndpointError,
};

/// The host app's own Google "Desktop app" OAuth client, approved by Google for per-user quota.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GooglePerUserQuotaClient {
    pub client_id: String,
    pub client_secret: String,
}

#[derive(Clone)]
pub struct GooglePerUserQuotaOAuthOptions {
    pub client: GooglePerUserQuotaClient,
    /// Where tokens and the DPoP key are kept: the OS keyring in apps, a fake in tests.
    pub secret_store: Arc<dyn SecretStore>,
    /// Overrides for tests; production uses Google's endpoints.
    pub authorize_url: Option<String>,
    pub token_url: Option<String>,
    pub transport: Arc<dyn OAuthTransport>,
}

pub const GOOGLE_PER_USER_QUOTA_SCOPE: &str =
    "https://www.googleapis.com/auth/generative-language.peruserquota";
pub const GOOGLE_PER_USER_QUOTA_SCOPES: &str =
    "openid email profile https://www.googleapis.com/auth/generative-language.peruserquota";
/// Google grants per-user quota access for 7 days; after that only a new sign-in renews it.
pub const GOOGLE_PER_USER_QUOTA_GRANT_LIFETIME_MS: f64 = 7.0 * 24.0 * 60.0 * 60.0 * 1000.0;

const AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const NAME: &str = "Google AI Ultra plan";
const LOGIN_LABEL: &str = "Sign in with Google (AI Ultra plan)";
const CALLBACK_PATH: &str = "/oauth2callback";
// Long enough to finish a plan upgrade checkout in the browser.
const CALLBACK_TIMEOUT_MS: u64 = 10 * 60 * 1000;
const KEYRING_PREFIX: &str = "google-per-user-quota:";
const UNPAID_SERVICES_TERMS_URL: &str = "https://ai.google.dev/gemini-api/terms#unpaid-services";
const SIGN_IN_AGAIN: &str =
    "Your Google AI Ultra plan sign-in is no longer valid. Run /login to sign in again.";
const GRANT_ENDED: &str =
    "Your Google AI Ultra plan sign-in is older than 7 days. Run /login to sign in again.";

/// What the keyring holds for one sign-in.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct KeyringSecrets {
    access: String,
    refresh: String,
    #[serde(rename = "dpopKey")]
    dpop_key: DpopKey,
    /// Latest `DPoP-Nonce` of a refresh response; saves a `use_dpop_nonce` round trip.
    #[serde(rename = "dpopNonce", default, skip_serializing_if = "Option::is_none")]
    dpop_nonce: Option<String>,
}

/// A sign-in that only a new `/login` can repair.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct GooglePerUserQuotaSignInRequiredError {
    pub code: String,
    pub message: String,
    #[source]
    pub reauthorization: OAuthReauthorizationRequiredError,
}

impl GooglePerUserQuotaSignInRequiredError {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            reauthorization: OAuthReauthorizationRequiredError::new(code, 401),
        }
    }
}

struct IdTokenIdentity {
    subject: String,
    email: Option<String>,
    issuer: String,
}

#[derive(Clone)]
struct SignInSession {
    verifier: String,
    nonce: String,
    dpop_key: DpopKey,
    redirect_uri: String,
}

fn sign_in_required(code: &str, message: &str) -> anyhow::Error {
    anyhow::Error::new(GooglePerUserQuotaSignInRequiredError::new(code, message))
}

fn base64url_decode(text: &str) -> Option<Vec<u8>> {
    let remainder = text.len() % 4;
    let padded = if remainder == 0 {
        text.to_owned()
    } else {
        format!("{text}{}", "=".repeat(4 - remainder))
    };
    URL_SAFE.decode(padded).ok()
}

fn random_token(byte_length: usize) -> anyhow::Result<String> {
    let rng = SystemRandom::new();
    let mut bytes = vec![0u8; byte_length];
    rng.fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("could not generate a random sign-in token"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// The token endpoint's own error code and description; never token material.
fn describe(prefix: &str, status: u16, body: &Value) -> String {
    let error = body.get("error").and_then(Value::as_str).unwrap_or("");
    let description = body
        .get("error_description")
        .and_then(Value::as_str)
        .unwrap_or("");
    format!("{prefix}: {status} {error} {description}")
        .trim()
        .to_owned()
}

fn non_empty<'a>(body: &'a Value, key: &str) -> Option<&'a str> {
    body.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn keyring_id_of(credential: &OAuthCredential) -> anyhow::Result<String> {
    credential
        .get_extra_str("keyringId")
        .filter(|keyring_id| !keyring_id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| sign_in_required("invalid_refresh_token", SIGN_IN_AGAIN))
}

fn grant_expires_of(credential: &OAuthCredential) -> f64 {
    credential
        .get_extra("grantExpires")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
}

/// Opaque, non-secret stand-ins for the tokens: they name the keyring entry and change whenever a
/// token does.
fn credential_handles(keyring_id: &str, secrets: &KeyringSecrets) -> (String, String) {
    let fingerprint = |token: &str| {
        URL_SAFE_NO_PAD
            .encode(Sha256::digest(token.as_bytes()))
            .chars()
            .take(16)
            .collect::<String>()
    };
    (
        format!("keyring:{keyring_id}:{}", fingerprint(&secrets.access)),
        format!("keyring:{keyring_id}:{}", fingerprint(&secrets.refresh)),
    )
}

#[derive(Clone)]
struct GooglePerUserQuotaFlow {
    client: GooglePerUserQuotaClient,
    secrets: Arc<dyn SecretStore>,
    authorize_url: String,
    token_url: String,
    transport: Arc<dyn OAuthTransport>,
}

impl GooglePerUserQuotaFlow {
    fn new(options: GooglePerUserQuotaOAuthOptions) -> Self {
        Self {
            client: options.client,
            secrets: options.secret_store,
            authorize_url: options
                .authorize_url
                .unwrap_or_else(|| AUTHORIZE_URL.to_owned()),
            token_url: options.token_url.unwrap_or_else(|| TOKEN_URL.to_owned()),
            transport: options.transport,
        }
    }

    fn now_ms(&self) -> f64 {
        self.transport.now_ms()
    }

    fn token_client(&self) -> TokenClient {
        TokenClient {
            client_id: self.client.client_id.clone(),
            client_secret: self.client.client_secret.clone(),
            token_url: self.token_url.clone(),
            transport: self.transport.clone(),
        }
    }

    async fn write_secrets(
        &self,
        keyring_id: &str,
        secrets: &KeyringSecrets,
    ) -> anyhow::Result<()> {
        let raw = serde_json::to_string(secrets)?;
        self.secrets
            .set(&format!("{KEYRING_PREFIX}{keyring_id}"), &raw)
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Could not save the Google AI Ultra plan sign-in to the OS keyring: {error}"
                )
            })
    }

    async fn read_secrets(&self, keyring_id: &str) -> anyhow::Result<KeyringSecrets> {
        let raw = self
            .secrets
            .get(&format!("{KEYRING_PREFIX}{keyring_id}"))
            .await?;
        let Some(raw) = raw else {
            return Err(sign_in_required("invalid_refresh_token", SIGN_IN_AGAIN));
        };
        serde_json::from_str::<KeyringSecrets>(&raw)
            .map_err(|_| sign_in_required("invalid_refresh_token", SIGN_IN_AGAIN))
    }

    /// Check issuer, audience, nonce and expiry as Google's docs require.
    fn check_id_token(
        &self,
        id_token: Option<&str>,
        nonce: &str,
    ) -> anyhow::Result<IdTokenIdentity> {
        let Some(id_token) = id_token else {
            anyhow::bail!("Google sign-in returned no ID token");
        };
        // The token comes straight from Google's token endpoint over TLS, so its claims are read
        // without verifying the signature (OpenID Connect Core 3.1.3.7).
        let claims = id_token
            .split('.')
            .nth(1)
            .and_then(base64url_decode)
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .ok_or_else(|| {
                anyhow::anyhow!("Google sign-in returned an ID token that failed validation")
            })?;
        let issuer = claims.get("iss").and_then(Value::as_str);
        let issuer_ok = matches!(
            issuer,
            Some("https://accounts.google.com") | Some("accounts.google.com")
        );
        let not_expired = claims
            .get("exp")
            .and_then(Value::as_f64)
            .is_some_and(|exp| exp * 1000.0 > self.now_ms() - 60_000.0);
        let audience_ok =
            claims.get("aud").and_then(Value::as_str) == Some(self.client.client_id.as_str());
        let nonce_ok = claims.get("nonce").and_then(Value::as_str) == Some(nonce);
        let subject = claims.get("sub").and_then(Value::as_str);
        let (Some(issuer), Some(subject)) = (issuer, subject) else {
            anyhow::bail!("Google sign-in returned an ID token that failed validation");
        };
        if !issuer_ok || !audience_ok || !nonce_ok || !not_expired {
            anyhow::bail!("Google sign-in returned an ID token that failed validation");
        }
        Ok(IdTokenIdentity {
            subject: subject.to_owned(),
            email: claims
                .get("email")
                .and_then(Value::as_str)
                .map(str::to_owned),
            issuer: issuer.to_owned(),
        })
    }

    async fn finish_sign_in(
        &self,
        code: &str,
        session: &SignInSession,
        signal: &AbortSignal,
    ) -> anyhow::Result<OAuthCredential> {
        // The code-exchange proof uses the code's hash as jti; a random jti fails and burns the
        // single-use code.
        let result = self
            .token_client()
            .request(
                &[
                    ("grant_type", "authorization_code"),
                    ("code", code),
                    ("code_verifier", session.verifier.as_str()),
                    ("redirect_uri", session.redirect_uri.as_str()),
                ],
                &session.dpop_key,
                Some(code),
                None,
                signal,
            )
            .await?;
        let body = &result.body;
        let access = non_empty(body, "access_token").map(str::to_owned);
        let refresh = non_empty(body, "refresh_token").map(str::to_owned);
        if result.status != 200 || access.is_none() || refresh.is_none() {
            let oauth_error = body.get("error").and_then(Value::as_str).map(str::to_owned);
            return Err(anyhow::Error::new(OAuthTokenEndpointError::with_facts(
                describe("Google sign-in failed", result.status, body),
                result.status,
                oauth_error,
                false,
            )));
        }
        let (Some(access), Some(refresh)) = (access, refresh) else {
            anyhow::bail!("Google sign-in failed");
        };
        let scopes: Vec<String> = body
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("")
            .split(' ')
            .filter(|scope| !scope.is_empty())
            .map(str::to_owned)
            .collect();
        if !scopes
            .iter()
            .any(|scope| scope == GOOGLE_PER_USER_QUOTA_SCOPE)
        {
            anyhow::bail!(
                "Google did not grant access to the Google AI Ultra plan. Sign in again and allow access."
            );
        }
        let identity =
            self.check_id_token(body.get("id_token").and_then(Value::as_str), &session.nonce)?;
        let keyring_id = random_token(16)?;
        let secrets = KeyringSecrets {
            access,
            refresh,
            dpop_key: session.dpop_key.clone(),
            dpop_nonce: result.nonce.clone(),
        };
        self.write_secrets(&keyring_id, &secrets).await?;
        let signed_in_at = self.now_ms();
        let grant_expires = signed_in_at + GOOGLE_PER_USER_QUOTA_GRANT_LIFETIME_MS;
        let expires_in = body
            .get("expires_in")
            .and_then(Value::as_f64)
            .unwrap_or(3599.0);
        let expires = (signed_in_at + expires_in * 1000.0).min(grant_expires);
        let (access_handle, refresh_handle) = credential_handles(&keyring_id, &secrets);
        let mut credential = OAuthCredential::new(access_handle, refresh_handle, expires);
        credential
            .extra
            .insert("subject".into(), json!(identity.subject));
        if let Some(email) = identity.email {
            credential.extra.insert("email".into(), json!(email));
        }
        credential
            .extra
            .insert("issuer".into(), json!(identity.issuer));
        credential
            .extra
            .insert("clientId".into(), json!(self.client.client_id));
        credential.extra.insert("scopes".into(), json!(scopes));
        credential
            .extra
            .insert("keyringId".into(), json!(keyring_id));
        credential
            .extra
            .insert("grantExpires".into(), json!(grant_expires));
        Ok(credential)
    }

    fn assert_grant_active(&self, credential: &OAuthCredential) -> anyhow::Result<()> {
        if self.now_ms() >= grant_expires_of(credential) {
            return Err(sign_in_required("refresh_token_expired", GRANT_ENDED));
        }
        Ok(())
    }

    async fn refresh_credential(
        &self,
        credential: &OAuthCredential,
        signal: &AbortSignal,
    ) -> anyhow::Result<OAuthCredential> {
        self.assert_grant_active(credential)?;
        let keyring_id = keyring_id_of(credential)?;
        let secrets = self.read_secrets(&keyring_id).await?;
        let result = self
            .token_client()
            .request(
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", secrets.refresh.as_str()),
                ],
                &secrets.dpop_key,
                None,
                secrets.dpop_nonce.as_deref(),
                signal,
            )
            .await?;
        let body = &result.body;
        let access = non_empty(body, "access_token").map(str::to_owned);
        if result.status != 200 || access.is_none() {
            let oauth_error = body.get("error").and_then(Value::as_str).map(str::to_owned);
            // Google's docs name these as final: the grant expired or was revoked, or the client
            // lost access.
            if matches!(
                oauth_error.as_deref(),
                Some("invalid_grant") | Some("unauthorized_client")
            ) {
                return Err(sign_in_required("invalid_grant", SIGN_IN_AGAIN));
            }
            return Err(anyhow::Error::new(OAuthTokenEndpointError::with_facts(
                describe("Google token refresh failed", result.status, body),
                result.status,
                oauth_error,
                false,
            )));
        }
        let Some(access) = access else {
            anyhow::bail!("Google token refresh failed");
        };
        let next = KeyringSecrets {
            access,
            refresh: body
                .get("refresh_token")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| secrets.refresh.clone()),
            dpop_key: secrets.dpop_key.clone(),
            dpop_nonce: result.nonce.clone().or(secrets.dpop_nonce.clone()),
        };
        self.write_secrets(&keyring_id, &next).await?;
        let expires_in = body
            .get("expires_in")
            .and_then(Value::as_f64)
            .unwrap_or(3599.0);
        let expires = (self.now_ms() + expires_in * 1000.0).min(grant_expires_of(credential));
        let (access_handle, refresh_handle) = credential_handles(&keyring_id, &next);
        let mut refreshed = credential.clone();
        refreshed.access = access_handle;
        refreshed.refresh = refresh_handle;
        refreshed.expires = expires;
        Ok(refreshed)
    }

    async fn model_auth(&self, credential: &OAuthCredential) -> anyhow::Result<ModelAuth> {
        self.assert_grant_active(credential)?;
        let secrets = self.read_secrets(&keyring_id_of(credential)?).await?;
        let mut headers = ProviderHeaders::new();
        headers.insert(
            "Authorization".into(),
            Some(format!("Bearer {}", secrets.access)),
        );
        Ok(ModelAuth {
            api_key: None,
            headers: Some(headers),
            base_url: None,
        })
    }

    /// Sign-out: forget the keyring entry. Google offers no confirmed revocation for DPoP-bound
    /// grants.
    async fn revoke_credential(
        &self,
        credential: &OAuthCredential,
    ) -> anyhow::Result<OAuthRevocationResult> {
        if let Some(keyring_id) = credential.get_extra_str("keyringId") {
            self.secrets
                .delete(&format!("{KEYRING_PREFIX}{keyring_id}"))
                .await?;
        }
        Ok(OAuthRevocationResult::RemoteRevocationUnconfirmed)
    }

    async fn sign_in(
        &self,
        interaction: &ProviderAuthInteraction,
    ) -> anyhow::Result<OAuthCredential> {
        let pkce = generate_pkce();
        let state = random_token(32)?;
        let nonce = random_token(32)?;
        let dpop_key = DpopKey::generate()?;
        let redirect_uri_cell: Arc<OnceLock<String>> = Arc::new(OnceLock::new());
        let complete: Complete<OAuthCredential> = {
            let flow = self.clone();
            let verifier = pkce.verifier.clone();
            let nonce = nonce.clone();
            let dpop_key = dpop_key.clone();
            let redirect_uri_cell = redirect_uri_cell.clone();
            let signal = interaction.signal.clone();
            Arc::new(move |code: String| -> CompletionFuture<OAuthCredential> {
                let flow = flow.clone();
                let verifier = verifier.clone();
                let nonce = nonce.clone();
                let dpop_key = dpop_key.clone();
                let redirect_uri_cell = redirect_uri_cell.clone();
                let signal = signal.clone();
                Box::pin(async move {
                    let redirect_uri = redirect_uri_cell
                        .get()
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("sign-in callback arrived before setup"))?;
                    let session = SignInSession {
                        verifier,
                        nonce,
                        dpop_key,
                        redirect_uri,
                    };
                    flow.finish_sign_in(&code, &session, &signal).await
                })
            })
        };
        // Loopback only, on a free port: Desktop app clients accept any port.
        let server = start_oauth_callback_server(OAuthCallbackServerOptions {
            provider_name: NAME.into(),
            host: "127.0.0.1".into(),
            port: 0,
            path: CALLBACK_PATH.into(),
            redirect_host: None,
            state: Some(state.clone()),
            cancel_path: None,
            complete,
            signal: Some(interaction.signal.clone()),
            timeout_ms: Some(CALLBACK_TIMEOUT_MS),
        })
        .await?;
        let redirect_uri = server.redirect_uri.clone();
        let _ = redirect_uri_cell.set(redirect_uri.clone());
        let outcome: anyhow::Result<OAuthCredential> = async {
            let mut authorize = Url::parse(&self.authorize_url)?;
            {
                let mut query = authorize.query_pairs_mut();
                query
                    .append_pair("client_id", &self.client.client_id)
                    .append_pair("redirect_uri", &redirect_uri)
                    .append_pair("response_type", "code")
                    .append_pair("scope", GOOGLE_PER_USER_QUOTA_SCOPES)
                    .append_pair("code_challenge", &pkce.challenge)
                    .append_pair("code_challenge_method", "S256")
                    .append_pair("state", &state)
                    .append_pair("nonce", &nonce);
            }
            interaction.notify(AuthEvent::AuthUrl {
                url: authorize.to_string(),
                instructions: None,
            });
            // Google's branding rules ask for this notice at sign-in. It follows the link because
            // clients may clear earlier output when they show the link.
            interaction.notify(AuthEvent::Info {
                message: "Requests on the Google AI Ultra plan follow Google's Unpaid Services terms: Google may log and review prompts and responses.".into(),
                links: Some(vec![AuthInfoLink {
                    label: Some("Unpaid Services terms".into()),
                    url: UNPAID_SERVICES_TERMS_URL.into(),
                }]),
            });
            let result = wait_for_callback_or_manual_input(
                interaction,
                Some(&server),
                "Continue with Google in your browser. If the browser is on another machine, paste the final URL from its address bar here:",
                &redirect_uri,
                None,
            )
            .await?;
            match result {
                CallbackOrManual::Callback(credential) => Ok(credential),
                CallbackOrManual::Manual(input) => {
                    // The URL the browser landed on after consent; a matching `state` proves it
                    // belongs to this sign-in.
                    let url = Url::parse(input.trim())
                        .map_err(|_| anyhow::anyhow!("Invalid sign-in redirect URL"))?;
                    let params: HashMap<String, String> = url
                        .query_pairs()
                        .map(|(key, value)| (key.into_owned(), value.into_owned()))
                        .collect();
                    if params.get("state").map(String::as_str) != Some(state.as_str()) {
                        anyhow::bail!("Sign-in state mismatch");
                    }
                    match params.get("error").map(String::as_str) {
                        Some("access_denied") => anyhow::bail!("Sign-in was canceled"),
                        Some(error) if !error.is_empty() => {
                            anyhow::bail!("Google sign-in failed: {error}")
                        }
                        _ => {}
                    }
                    let code = params
                        .get("code")
                        .filter(|code| !code.is_empty())
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("Missing authorization code"))?;
                    interaction.notify(AuthEvent::Progress {
                        message: "Finishing sign-in...".into(),
                    });
                    let session = SignInSession {
                        verifier: pkce.verifier.clone(),
                        nonce: nonce.clone(),
                        dpop_key: dpop_key.clone(),
                        redirect_uri: redirect_uri.clone(),
                    };
                    self.finish_sign_in(&code, &session, &interaction.signal)
                        .await
                }
            }
        }
        .await;
        server.close();
        outcome
    }
}

#[async_trait]
impl OAuthAuth for GooglePerUserQuotaFlow {
    fn name(&self) -> &str {
        NAME
    }

    fn is_subscription(&self) -> bool {
        true
    }

    fn login_label(&self) -> Option<&str> {
        Some(LOGIN_LABEL)
    }

    async fn login(
        &self,
        interaction: &ProviderAuthInteraction,
    ) -> anyhow::Result<OAuthCredential> {
        self.sign_in(interaction).await
    }

    async fn refresh(
        &self,
        credential: &OAuthCredential,
        signal: &AbortSignal,
    ) -> anyhow::Result<OAuthCredential> {
        self.refresh_credential(credential, signal).await
    }

    fn has_revoke(&self) -> bool {
        true
    }

    async fn revoke(
        &self,
        credential: &OAuthCredential,
        _options: Option<LogoutOptions>,
    ) -> anyhow::Result<OAuthRevocationResult> {
        self.revoke_credential(credential).await
    }

    async fn to_auth(&self, credential: &OAuthCredential) -> anyhow::Result<ModelAuth> {
        self.model_auth(credential).await
    }
}

/// The Google per-user quota sign-in for the host app's own Google client.
pub fn create_google_per_user_quota_oauth(
    options: GooglePerUserQuotaOAuthOptions,
) -> Arc<dyn OAuthAuth> {
    Arc::new(GooglePerUserQuotaFlow::new(options))
}

#[cfg(test)]
#[path = "google_per_user_quota_tests.rs"]
mod tests;
