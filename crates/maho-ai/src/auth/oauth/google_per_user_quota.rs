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
//! senpi ships no client: Google approves each app's client separately and forbids reusing
//! another app's.

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::auth::oauth::callback_server::{
    CallbackOrManual, Complete, CompletionFuture, OAuthCallbackServer, OAuthCallbackServerOptions,
    start_oauth_callback_server, wait_for_callback_or_manual_input,
};
use crate::auth::oauth::pkce::{Pkce, generate_pkce};
use crate::auth::secret_store::SecretStore;
use crate::auth::types::{
    AuthEvent, AuthInfoLink, LogoutOptions, ModelAuth, OAuthAuth, OAuthCredential,
    OAuthRevocationResult, ProviderAuthInteraction,
};
use crate::utils::abort::AbortSignal;
use crate::utils::oauth_refresh_error::OAuthTokenEndpointError;

/// The host app's own Google "Desktop app" OAuth client, approved by Google for per-user quota.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GooglePerUserQuotaClient {
    pub client_id: String,
    pub client_secret: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GooglePerUserQuotaEndpoints {
    pub authorize_url: String,
    pub token_url: String,
}

impl Default for GooglePerUserQuotaEndpoints {
    fn default() -> Self {
        Self {
            authorize_url: AUTHORIZE_URL.to_owned(),
            token_url: TOKEN_URL.to_owned(),
        }
    }
}

/// Clock in epoch milliseconds; injectable for tests.
pub type GooglePerUserQuotaNow = Arc<dyn Fn() -> f64 + Send + Sync>;

#[derive(Clone)]
pub struct GooglePerUserQuotaOAuthOptions {
    pub client: GooglePerUserQuotaClient,
    /// Where tokens and the DPoP key are kept: the OS keyring in apps, a fake in tests.
    pub secret_store: Arc<dyn SecretStore>,
    /// Overrides for tests; production uses Google's endpoints.
    pub endpoints: GooglePerUserQuotaEndpoints,
    /// Clock in epoch milliseconds; injectable for tests.
    pub now: Option<GooglePerUserQuotaNow>,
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
const CALLBACK_PATH: &str = "/oauth2callback";
// Long enough to finish a plan upgrade checkout in the browser.
const CALLBACK_TIMEOUT_MS: u64 = 10 * 60 * 1000;
const TOKEN_TIMEOUT_MS: u64 = 30_000;
const KEYRING_PREFIX: &str = "google-per-user-quota:";
const UNPAID_SERVICES_TERMS_URL: &str = "https://ai.google.dev/gemini-api/terms#unpaid-services";
const SIGN_IN_AGAIN: &str =
    "Your Google AI Ultra plan sign-in is no longer valid. Run /login to sign in again.";
const GRANT_ENDED: &str =
    "Your Google AI Ultra plan sign-in is older than 7 days. Run /login to sign in again.";

/// P-256 private key in JWK form. The DPoP header carries only the public `kty`, `crv`, `x`, `y`.
/// `d` holds the base64url PKCS#8 document ring generates and reloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct EcPrivateJwk {
    kty: String,
    crv: String,
    x: String,
    y: String,
    d: String,
}

/// What the keyring holds for one sign-in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct KeyringSecrets {
    access: String,
    refresh: String,
    #[serde(rename = "dpopKey")]
    dpop_key: EcPrivateJwk,
    /// Latest `DPoP-Nonce` of a token response; saves a `use_dpop_nonce` round trip.
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "dpopNonce")]
    dpop_nonce: Option<String>,
}

struct TokenResult {
    status: u16,
    body: Value,
    nonce: Option<String>,
    /// Google's clock in Unix seconds, from the `Date` header.
    server_time: Option<i64>,
}

/// A sign-in that only a new `/login` can repair.
#[derive(Debug, Clone)]
pub struct GooglePerUserQuotaSignInRequiredError {
    pub code: String,
    pub status: u16,
    pub message: String,
    pub cause: Option<OAuthTokenEndpointError>,
}

impl GooglePerUserQuotaSignInRequiredError {
    fn new(code: &str, message: &str, cause: Option<OAuthTokenEndpointError>) -> Self {
        Self {
            code: code.to_owned(),
            status: 401,
            message: message.to_owned(),
            cause,
        }
    }

    /// The same refusal with the refresh-error facts the pool reads (credential refused).
    pub fn endpoint_error(&self) -> OAuthTokenEndpointError {
        OAuthTokenEndpointError::with_facts(
            self.message.clone(),
            self.status,
            Some(self.code.clone()),
            true,
        )
    }
}

impl std::fmt::Display for GooglePerUserQuotaSignInRequiredError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for GooglePerUserQuotaSignInRequiredError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause
            .as_ref()
            .map(|cause| cause as &(dyn std::error::Error + 'static))
    }
}

fn base64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn base64url_decode(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text.trim_end_matches('=')).ok()
}

fn random_token(byte_length: usize) -> anyhow::Result<String> {
    use ring::rand::SecureRandom;
    let mut bytes = vec![0u8; byte_length];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("Failed to create a random token"))?;
    Ok(base64url(&bytes))
}

fn sha256_base64url(text: &str) -> String {
    base64url(&Sha256::digest(text.as_bytes()))
}

fn create_dpop_key() -> anyhow::Result<EcPrivateJwk> {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
        .map_err(|_| anyhow::anyhow!("Failed to create the DPoP key"))?;
    let key_pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
        .map_err(|_| anyhow::anyhow!("Failed to create the DPoP key"))?;
    let public = key_pair.public_key().as_ref();
    if public.len() != 65 || public[0] != 0x04 {
        anyhow::bail!("Failed to create the DPoP key");
    }
    Ok(EcPrivateJwk {
        kty: "EC".to_owned(),
        crv: "P-256".to_owned(),
        x: base64url(&public[1..33]),
        y: base64url(&public[33..65]),
        d: base64url(pkcs8.as_ref()),
    })
}

fn key_pair(key: &EcPrivateJwk) -> anyhow::Result<EcdsaKeyPair> {
    let der =
        base64url_decode(&key.d).ok_or_else(|| anyhow::anyhow!("Failed to read the DPoP key"))?;
    let rng = SystemRandom::new();
    EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &der, &rng)
        .map_err(|_| anyhow::anyhow!("Failed to read the DPoP key"))
}

fn system_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0)
}

fn json_number(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9_007_199_254_740_991.0 {
        Value::from(value as i64)
    } else {
        Value::from(value)
    }
}

struct SignInSession {
    verifier: String,
    nonce: String,
    dpop_key: EcPrivateJwk,
    redirect_uri: String,
}

struct Provenance {
    subject: String,
    email: Option<String>,
    issuer: String,
}

struct Handles {
    access: String,
    refresh: String,
}

struct ProofClaims {
    jti: String,
    nonce: Option<String>,
    iat: Option<i64>,
}

#[derive(Clone)]
struct GooglePerUserQuotaFlow {
    client: GooglePerUserQuotaClient,
    secrets: Arc<dyn SecretStore>,
    endpoints: GooglePerUserQuotaEndpoints,
    now: GooglePerUserQuotaNow,
}

impl GooglePerUserQuotaFlow {
    fn new(options: GooglePerUserQuotaOAuthOptions) -> Self {
        Self {
            client: options.client,
            secrets: options.secret_store,
            endpoints: options.endpoints,
            now: options.now.unwrap_or_else(|| Arc::new(system_now)),
        }
    }

    fn now(&self) -> f64 {
        (self.now)()
    }

    async fn login(
        &self,
        interaction: &ProviderAuthInteraction,
    ) -> anyhow::Result<OAuthCredential> {
        let pkce = generate_pkce();
        let state = random_token(32)?;
        let nonce = random_token(32)?;
        let dpop_key = create_dpop_key()?;
        let redirect_uri: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let complete: Complete<OAuthCredential> = {
            let flow = self.clone();
            let verifier = pkce.verifier.clone();
            let session_nonce = nonce.clone();
            let session_key = dpop_key.clone();
            let redirect_uri = redirect_uri.clone();
            let signal = interaction.signal.clone();
            Arc::new(move |code: String| -> CompletionFuture<OAuthCredential> {
                let flow = flow.clone();
                let verifier = verifier.clone();
                let session_nonce = session_nonce.clone();
                let session_key = session_key.clone();
                let redirect_uri = redirect_uri.clone();
                let signal = signal.clone();
                Box::pin(async move {
                    let redirect_uri = redirect_uri
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone()
                        .unwrap_or_default();
                    let session = SignInSession {
                        verifier,
                        nonce: session_nonce,
                        dpop_key: session_key,
                        redirect_uri,
                    };
                    flow.finish_sign_in(&code, &session, None, &signal).await
                })
            })
        };

        // Loopback only, on a free port: Desktop app clients accept any port.
        let callback: OAuthCallbackServer<OAuthCredential> =
            start_oauth_callback_server(OAuthCallbackServerOptions {
                provider_name: NAME.to_owned(),
                host: "127.0.0.1".to_owned(),
                port: 0,
                path: CALLBACK_PATH.to_owned(),
                redirect_host: None,
                state: Some(state.clone()),
                cancel_path: None,
                complete,
                signal: Some(interaction.signal.clone()),
                timeout_ms: Some(CALLBACK_TIMEOUT_MS),
            })
            .await?;
        *redirect_uri
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(callback.redirect_uri.clone());

        let outcome = self
            .finish_login(interaction, &state, &nonce, &pkce, &dpop_key, &callback)
            .await;
        callback.close();
        outcome
    }

    // The URL the browser landed on after consent; a matching `state` proves it belongs to this
    // sign-in.
    async fn finish_login(
        &self,
        interaction: &ProviderAuthInteraction,
        state: &str,
        nonce: &str,
        pkce: &Pkce,
        dpop_key: &EcPrivateJwk,
        callback: &OAuthCallbackServer<OAuthCredential>,
    ) -> anyhow::Result<OAuthCredential> {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", &self.client.client_id)
            .append_pair("redirect_uri", &callback.redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("scope", GOOGLE_PER_USER_QUOTA_SCOPES)
            .append_pair("code_challenge", &pkce.challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", state)
            .append_pair("nonce", nonce)
            .finish();
        interaction.notify(AuthEvent::AuthUrl {
            url: format!("{}?{query}", self.endpoints.authorize_url),
            instructions: None,
        });
        // Google's branding rules ask for this notice at sign-in. It follows the link because
        // clients may clear earlier output when they show the link.
        interaction.notify(AuthEvent::Info {
            message: "Requests on the Google AI Ultra plan follow Google's Unpaid Services terms: Google may log and review prompts and responses.".to_owned(),
            links: Some(vec![AuthInfoLink {
                url: UNPAID_SERVICES_TERMS_URL.to_owned(),
                label: Some("Unpaid Services terms".to_owned()),
            }]),
        });

        let result = wait_for_callback_or_manual_input(
            interaction,
            Some(callback),
            "Continue with Google in your browser. If the browser is on another machine, paste the final URL from its address bar here:",
            &callback.redirect_uri,
        )
        .await?;
        match result {
            CallbackOrManual::Callback(credential) => Ok(credential),
            CallbackOrManual::Manual(input) => {
                let url = url::Url::parse(input.trim())?;
                let param = |name: &str| -> Option<String> {
                    url.query_pairs()
                        .find(|(key, _)| key == name)
                        .map(|(_, value)| value.into_owned())
                };
                if param("state").as_deref() != Some(state) {
                    anyhow::bail!("Sign-in state mismatch");
                }
                if let Some(error) = param("error") {
                    if error == "access_denied" {
                        anyhow::bail!("Sign-in was canceled");
                    }
                    anyhow::bail!("Google sign-in failed: {error}");
                }
                let Some(code) = param("code").filter(|code| !code.is_empty()) else {
                    anyhow::bail!("Missing authorization code");
                };
                interaction.notify(AuthEvent::Progress {
                    message: "Finishing sign-in...".to_owned(),
                });
                let session = SignInSession {
                    verifier: pkce.verifier.clone(),
                    nonce: nonce.to_owned(),
                    dpop_key: dpop_key.clone(),
                    redirect_uri: callback.redirect_uri.clone(),
                };
                self.finish_sign_in(&code, &session, Some(interaction), &interaction.signal)
                    .await
            }
        }
    }

    async fn finish_sign_in(
        &self,
        code: &str,
        session: &SignInSession,
        interaction: Option<&ProviderAuthInteraction>,
        signal: &AbortSignal,
    ) -> anyhow::Result<OAuthCredential> {
        if let Some(interaction) = interaction {
            interaction.notify(AuthEvent::Progress {
                message: "Finishing sign-in...".to_owned(),
            });
        }
        // The code-exchange proof uses the code's hash as jti; a random jti fails and burns the
        // single-use code.
        let jti = sha256_base64url(code);
        let params = vec![
            ("grant_type".to_owned(), "authorization_code".to_owned()),
            ("code".to_owned(), code.to_owned()),
            ("code_verifier".to_owned(), session.verifier.clone()),
            ("redirect_uri".to_owned(), session.redirect_uri.clone()),
        ];
        let result = self
            .request_token(
                &params,
                &session.dpop_key,
                &|| Ok(jti.clone()),
                None,
                Some(signal),
            )
            .await?;
        let access_token = body_str(&result.body, "access_token");
        let refresh_token = body_str(&result.body, "refresh_token");
        if result.status != 200 || access_token.is_none() || refresh_token.is_none() {
            return Err(anyhow::Error::new(OAuthTokenEndpointError::with_facts(
                describe("Google sign-in failed", result.status, &result.body),
                result.status,
                body_str(&result.body, "error").map(str::to_owned),
                false,
            )));
        }
        let scopes: Vec<String> = result
            .body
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
        let identity = self.check_id_token(body_str(&result.body, "id_token"), &session.nonce)?;
        let keyring_id = random_token(16)?;
        // Google asks clients to cache the exchange's DPoP nonce for the next token request.
        let secrets = KeyringSecrets {
            access: access_token.unwrap_or_default().to_owned(),
            refresh: refresh_token.unwrap_or_default().to_owned(),
            dpop_key: session.dpop_key.clone(),
            dpop_nonce: result.nonce.clone(),
        };
        self.write_secrets(&keyring_id, &secrets).await?;
        let signed_in_at = self.now();
        let grant_expires = signed_in_at + GOOGLE_PER_USER_QUOTA_GRANT_LIFETIME_MS;
        let expires_in = result
            .body
            .get("expires_in")
            .and_then(Value::as_f64)
            .unwrap_or(3599.0);
        let expires = f64::min(signed_in_at + expires_in * 1000.0, grant_expires);
        let handles = keyring_handles(&keyring_id, &secrets);
        let mut credential = OAuthCredential::new(handles.access, handles.refresh, expires)
            .with_extra("subject", json!(identity.subject))
            .with_extra("issuer", json!(identity.issuer))
            .with_extra("clientId", json!(self.client.client_id))
            .with_extra("scopes", json!(scopes))
            .with_extra("keyringId", json!(keyring_id))
            .with_extra("grantExpires", json_number(grant_expires));
        if let Some(email) = identity.email {
            credential = credential.with_extra("email", json!(email));
        }
        Ok(credential)
    }

    /// Check issuer, audience, nonce and expiry as Google's docs require.
    fn check_id_token(&self, id_token: Option<&str>, nonce: &str) -> anyhow::Result<Provenance> {
        let Some(id_token) = id_token else {
            anyhow::bail!("Google sign-in returned no ID token");
        };
        // The token comes straight from Google's token endpoint over TLS, so its claims are read
        // without verifying the signature (OpenID Connect Core 3.1.3.7).
        let payload = id_token.split('.').nth(1).unwrap_or("");
        let bytes = base64url_decode(payload).ok_or_else(invalid_id_token)?;
        let claims: Value = serde_json::from_slice(&bytes).map_err(|_| invalid_id_token())?;
        let issuer = claims.get("iss").and_then(Value::as_str);
        let issuer_ok = matches!(
            issuer,
            Some("https://accounts.google.com") | Some("accounts.google.com")
        );
        let not_expired = claims
            .get("exp")
            .and_then(Value::as_f64)
            .is_some_and(|exp| exp * 1000.0 > self.now() - 60_000.0);
        let audience_ok =
            claims.get("aud").and_then(Value::as_str) == Some(self.client.client_id.as_str());
        let nonce_ok = claims.get("nonce").and_then(Value::as_str) == Some(nonce);
        let subject = claims.get("sub").and_then(Value::as_str);
        let (true, true, true, true, Some(subject)) =
            (issuer_ok, audience_ok, nonce_ok, not_expired, subject)
        else {
            return Err(invalid_id_token());
        };
        Ok(Provenance {
            subject: subject.to_owned(),
            email: claims
                .get("email")
                .and_then(Value::as_str)
                .map(str::to_owned),
            issuer: issuer.unwrap_or_default().to_owned(),
        })
    }

    async fn refresh(
        &self,
        credential: &OAuthCredential,
        signal: &AbortSignal,
    ) -> anyhow::Result<OAuthCredential> {
        self.assert_grant_active(credential)?;
        let keyring_id = keyring_id_of(credential)?;
        let secrets = self.read_secrets(&keyring_id).await?;
        let params = vec![
            ("grant_type".to_owned(), "refresh_token".to_owned()),
            ("refresh_token".to_owned(), secrets.refresh.clone()),
        ];
        let result = self
            .request_token(
                &params,
                &secrets.dpop_key,
                &|| random_token(24),
                secrets.dpop_nonce.clone(),
                Some(signal),
            )
            .await?;
        let access_token = body_str(&result.body, "access_token");
        if result.status != 200 || access_token.is_none() {
            // Google's docs name these as final: the grant expired or was revoked, or the client
            // lost access.
            if matches!(
                body_str(&result.body, "error"),
                Some("invalid_grant" | "unauthorized_client")
            ) {
                return Err(anyhow::Error::new(
                    GooglePerUserQuotaSignInRequiredError::new(
                        "invalid_grant",
                        SIGN_IN_AGAIN,
                        Some(OAuthTokenEndpointError::new(
                            describe("refresh", result.status, &result.body),
                            result.status,
                        )),
                    ),
                ));
            }
            return Err(anyhow::Error::new(OAuthTokenEndpointError::with_facts(
                describe("Google token refresh failed", result.status, &result.body),
                result.status,
                body_str(&result.body, "error").map(str::to_owned),
                false,
            )));
        }
        let next = KeyringSecrets {
            access: access_token.unwrap_or_default().to_owned(),
            refresh: body_str(&result.body, "refresh_token")
                .map(str::to_owned)
                .unwrap_or_else(|| secrets.refresh.clone()),
            dpop_key: secrets.dpop_key.clone(),
            dpop_nonce: result.nonce.clone().or_else(|| secrets.dpop_nonce.clone()),
        };
        self.write_secrets(&keyring_id, &next).await?;
        let handles = keyring_handles(&keyring_id, &next);
        let expires_in = result
            .body
            .get("expires_in")
            .and_then(Value::as_f64)
            .unwrap_or(3599.0);
        let mut renewed = credential.clone();
        renewed.access = handles.access;
        renewed.refresh = handles.refresh;
        renewed.expires = f64::min(
            self.now() + expires_in * 1000.0,
            grant_expires_of(credential),
        );
        Ok(renewed)
    }

    async fn to_auth(&self, credential: &OAuthCredential) -> anyhow::Result<ModelAuth> {
        self.assert_grant_active(credential)?;
        let secrets = self.read_secrets(&keyring_id_of(credential)?).await?;
        let mut headers = crate::types::ProviderHeaders::new();
        headers.insert(
            "Authorization".to_owned(),
            Some(format!("Bearer {}", secrets.access)),
        );
        Ok(ModelAuth {
            headers: Some(headers),
            ..Default::default()
        })
    }

    /// Sign-out: forget the keyring entry. Google offers no confirmed revocation for DPoP-bound
    /// grants.
    async fn revoke(&self, credential: &OAuthCredential) -> anyhow::Result<OAuthRevocationResult> {
        if let Some(keyring_id) = credential.get_extra_str("keyringId")
            && !keyring_id.is_empty()
        {
            self.secrets
                .delete(&format!("{KEYRING_PREFIX}{keyring_id}"))
                .await?;
        }
        Ok(OAuthRevocationResult::RemoteRevocationUnconfirmed)
    }

    fn assert_grant_active(&self, credential: &OAuthCredential) -> anyhow::Result<()> {
        if self.now() >= grant_expires_of(credential) {
            return Err(anyhow::Error::new(
                GooglePerUserQuotaSignInRequiredError::new(
                    "refresh_token_expired",
                    GRANT_ENDED,
                    None,
                ),
            ));
        }
        Ok(())
    }

    async fn read_secrets(&self, keyring_id: &str) -> anyhow::Result<KeyringSecrets> {
        let raw = self
            .secrets
            .get(&format!("{KEYRING_PREFIX}{keyring_id}"))
            .await?;
        if let Some(raw) = raw
            && let Ok(secrets) = serde_json::from_str::<KeyringSecrets>(&raw)
        {
            let key = &secrets.dpop_key;
            let key_ok = [
                key.kty.as_str(),
                key.crv.as_str(),
                key.x.as_str(),
                key.y.as_str(),
                key.d.as_str(),
            ]
            .iter()
            .all(|field| !field.is_empty())
                && key_pair(key).is_ok();
            if key_ok {
                return Ok(secrets);
            }
        }
        Err(anyhow::Error::new(
            GooglePerUserQuotaSignInRequiredError::new(
                "invalid_refresh_token",
                SIGN_IN_AGAIN,
                None,
            ),
        ))
    }

    async fn write_secrets(
        &self,
        keyring_id: &str,
        secrets: &KeyringSecrets,
    ) -> anyhow::Result<()> {
        let value = serde_json::to_string(secrets)?;
        self.secrets
            .set(&format!("{KEYRING_PREFIX}{keyring_id}"), &value)
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Could not save the Google AI Ultra plan sign-in to the OS keyring: {error}"
                )
            })
    }

    /// POST to the token endpoint with a DPoP proof. Two rejections are retried once each, in
    /// either order: a missing or stale nonce (`use_dpop_nonce` with a fresh `DPoP-Nonce`), and a
    /// local clock ahead of Google's (`invalid_dpop_proof`; the retry takes the proof time from
    /// the `Date` header).
    async fn request_token(
        &self,
        params: &[(String, String)],
        dpop_key: &EcPrivateJwk,
        jti: &(dyn Fn() -> anyhow::Result<String> + Send + Sync),
        initial_nonce: Option<String>,
        signal: Option<&AbortSignal>,
    ) -> anyhow::Result<TokenResult> {
        let mut nonce = initial_nonce;
        let mut iat: Option<i64> = None;
        let first_proof = self.create_proof(
            dpop_key,
            &ProofClaims {
                jti: jti()?,
                nonce: nonce.clone(),
                iat,
            },
        )?;
        let mut result = self.post_token(params, &first_proof, signal).await?;
        for _ in 0..2 {
            let error = body_str(&result.body, "error").unwrap_or("");
            if error == "use_dpop_nonce" && result.nonce.is_some() && nonce != result.nonce {
                nonce = result.nonce.clone();
            } else if error == "invalid_dpop_proof" && iat.is_none() && result.server_time.is_some()
            {
                iat = result.server_time;
            } else {
                break;
            }
            let proof = self.create_proof(
                dpop_key,
                &ProofClaims {
                    jti: jti()?,
                    nonce: nonce.clone(),
                    iat,
                },
            )?;
            result = self.post_token(params, &proof, signal).await?;
        }
        // Keep the newest nonce, else the one the successful request used.
        let kept_nonce = result.nonce.clone().or(nonce);
        result.nonce = kept_nonce;
        Ok(result)
    }

    /// Sign a DPoP proof. ring's fixed ECDSA signatures are raw R||S (64 bytes), the format
    /// Google requires.
    fn create_proof(
        &self,
        dpop_key: &EcPrivateJwk,
        claims: &ProofClaims,
    ) -> anyhow::Result<String> {
        let header = json!({
            "typ": "dpop+jwt",
            "alg": "ES256",
            "jwk": {
                "kty": dpop_key.kty.clone(),
                "crv": dpop_key.crv.clone(),
                "x": dpop_key.x.clone(),
                "y": dpop_key.y.clone(),
            },
        });
        let mut payload = Map::new();
        payload.insert("jti".to_owned(), Value::String(claims.jti.clone()));
        if let Some(nonce) = &claims.nonce {
            payload.insert("nonce".to_owned(), Value::String(nonce.clone()));
        }
        payload.insert("htm".to_owned(), Value::String("POST".to_owned()));
        payload.insert(
            "htu".to_owned(),
            Value::String(self.endpoints.token_url.clone()),
        );
        let iat = claims
            .iat
            .unwrap_or_else(|| (self.now() / 1000.0).floor() as i64);
        payload.insert("iat".to_owned(), Value::from(iat));
        let header_part = base64url(&serde_json::to_vec(&header)?);
        let payload_part = base64url(&serde_json::to_vec(&Value::Object(payload))?);
        let input = format!("{header_part}.{payload_part}");
        let signing_key = key_pair(dpop_key)?;
        let signature = signing_key
            .sign(&SystemRandom::new(), input.as_bytes())
            .map_err(|_| anyhow::anyhow!("Failed to sign the DPoP proof"))?;
        Ok(format!("{input}.{}", base64url(signature.as_ref())))
    }

    async fn post_token(
        &self,
        params: &[(String, String)],
        dpop: &str,
        signal: Option<&AbortSignal>,
    ) -> anyhow::Result<TokenResult> {
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        for (name, value) in params {
            form.append_pair(name, value);
        }
        form.append_pair("client_id", &self.client.client_id);
        form.append_pair("client_secret", &self.client.client_secret);
        let body = form.finish();
        let client = crate::utils::http_client::shared_http_client();
        let request = client
            .post(&self.endpoints.token_url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Accept", "application/json")
            .header("DPoP", dpop)
            .body(body);
        let send = async move {
            tokio::time::timeout(Duration::from_millis(TOKEN_TIMEOUT_MS), request.send())
                .await
                .map_err(|_| anyhow::anyhow!("Google token endpoint timed out"))?
                .map_err(|error| anyhow::anyhow!("Google token endpoint request failed: {error}"))
        };
        let response = match signal {
            Some(signal) => {
                tokio::select! {
                    biased;
                    () = signal.cancelled() => anyhow::bail!("Request was aborted"),
                    result = send => result?,
                }
            }
            None => send.await?,
        };
        let status = response.status().as_u16();
        let nonce = response
            .headers()
            .get("dpop-nonce")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let server_time = response
            .headers()
            .get("date")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| chrono::DateTime::parse_from_rfc2822(value).ok())
            .map(|at| at.timestamp());
        let text = response
            .text()
            .await
            .map_err(|error| anyhow::anyhow!("Google token endpoint response failed: {error}"))?;
        let body = match serde_json::from_str::<Value>(&text) {
            Ok(value @ Value::Object(_)) => value,
            _ => json!({ "error": format!("HTTP {status}") }),
        };
        Ok(TokenResult {
            status,
            body,
            nonce,
            server_time,
        })
    }
}

fn invalid_id_token() -> anyhow::Error {
    anyhow::anyhow!("Google sign-in returned an ID token that failed validation")
}

fn body_str<'a>(body: &'a Value, key: &str) -> Option<&'a str> {
    body.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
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

fn keyring_id_of(credential: &OAuthCredential) -> anyhow::Result<String> {
    match credential.get_extra_str("keyringId") {
        Some(keyring_id) if !keyring_id.is_empty() => Ok(keyring_id.to_owned()),
        _ => Err(anyhow::Error::new(
            GooglePerUserQuotaSignInRequiredError::new(
                "invalid_refresh_token",
                SIGN_IN_AGAIN,
                None,
            ),
        )),
    }
}

fn grant_expires_of(credential: &OAuthCredential) -> f64 {
    credential
        .get_extra("grantExpires")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
}

/// Opaque, non-secret stand-ins for the tokens: they name the keyring entry and change whenever a
/// token does.
fn keyring_handles(keyring_id: &str, secrets: &KeyringSecrets) -> Handles {
    let fingerprint =
        |token: &str| -> String { sha256_base64url(token).chars().take(16).collect() };
    Handles {
        access: format!("keyring:{keyring_id}:{}", fingerprint(&secrets.access)),
        refresh: format!("keyring:{keyring_id}:{}", fingerprint(&secrets.refresh)),
    }
}

/// The Google per-user quota sign-in for the host app's own Google client.
pub struct GooglePerUserQuotaOAuth {
    flow: GooglePerUserQuotaFlow,
}

pub fn create_google_per_user_quota_oauth(
    options: GooglePerUserQuotaOAuthOptions,
) -> Arc<dyn OAuthAuth> {
    Arc::new(GooglePerUserQuotaOAuth {
        flow: GooglePerUserQuotaFlow::new(options),
    })
}

#[async_trait]
impl OAuthAuth for GooglePerUserQuotaOAuth {
    fn name(&self) -> &str {
        NAME
    }

    fn is_subscription(&self) -> bool {
        true
    }

    fn login_label(&self) -> Option<&str> {
        Some("Sign in with Google (AI Ultra plan)")
    }

    async fn login(
        &self,
        interaction: &ProviderAuthInteraction,
    ) -> anyhow::Result<OAuthCredential> {
        self.flow.login(interaction).await
    }

    async fn refresh(
        &self,
        credential: &OAuthCredential,
        signal: &AbortSignal,
    ) -> anyhow::Result<OAuthCredential> {
        self.flow.refresh(credential, signal).await
    }

    fn has_revoke(&self) -> bool {
        true
    }

    async fn revoke(
        &self,
        credential: &OAuthCredential,
        _options: Option<LogoutOptions>,
    ) -> anyhow::Result<OAuthRevocationResult> {
        self.flow.revoke(credential).await
    }

    async fn to_auth(&self, credential: &OAuthCredential) -> anyhow::Result<ModelAuth> {
        self.flow.to_auth(credential).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::types::{AuthInteraction, AuthPrompt};
    use crate::utils::abort::AbortController;
    use async_trait::async_trait;
    use std::collections::{HashMap, VecDeque};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::watch;

    const START_MS: f64 = 1_796_870_400_000.0;
    const CLIENT_ID: &str = "fake-client-id.example.invalid";
    const CLIENT_SECRET: &str = "fake-client-secret";

    #[derive(Default)]
    struct FakeKeyring {
        entries: Mutex<HashMap<String, String>>,
    }

    #[async_trait]
    impl SecretStore for FakeKeyring {
        async fn get(&self, name: &str) -> anyhow::Result<Option<String>> {
            Ok(self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(name)
                .cloned())
        }

        async fn set(&self, name: &str, value: &str) -> anyhow::Result<()> {
            self.entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(name.to_owned(), value.to_owned());
            Ok(())
        }

        async fn delete(&self, name: &str) -> anyhow::Result<()> {
            self.entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(name);
            Ok(())
        }
    }

    #[derive(Debug, Clone)]
    struct TokenReply {
        status: u16,
        body: Value,
        headers: Vec<(String, String)>,
    }

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        params: HashMap<String, String>,
        proof_header: Value,
        proof_payload: Value,
    }

    enum QueuedReply {
        Fixed(TokenReply),
        Default { headers: Vec<(String, String)> },
    }

    struct EndpointState {
        requests: Mutex<Vec<RecordedRequest>>,
        replies: Mutex<VecDeque<QueuedReply>>,
        nonce: Mutex<String>,
        scope: Mutex<String>,
        issued: AtomicUsize,
    }

    struct MockTokenEndpoint {
        url: String,
        state: Arc<EndpointState>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockTokenEndpoint {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn id_token(claims: &Value) -> String {
        let header = base64url(br#"{"alg":"none"}"#);
        let payload = base64url(&serde_json::to_vec(claims).expect("claims"));
        format!("{header}.{payload}.x")
    }

    fn default_reply(state: &EndpointState, request: &RecordedRequest) -> TokenReply {
        let issued = state.issued.fetch_add(1, Ordering::SeqCst) + 1;
        let access = format!("access-token-{issued}");
        if request.params.get("grant_type").map(String::as_str) == Some("refresh_token") {
            return TokenReply {
                status: 200,
                body: json!({
                    "access_token": access,
                    "expires_in": 3599,
                    "token_type": "Bearer",
                }),
                headers: Vec::new(),
            };
        }
        let nonce = state
            .nonce
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let scope = state
            .scope
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let id_token = id_token(&json!({
            "iss": "https://accounts.google.com",
            "aud": CLIENT_ID,
            "sub": "subject-1",
            "email": "user@example.com",
            "nonce": nonce,
            "exp": (START_MS / 1000.0) as i64 + 3600,
        }));
        TokenReply {
            status: 200,
            body: json!({
                "access_token": access,
                "refresh_token": "refresh-token-secret",
                "expires_in": 3599,
                "scope": scope,
                "token_type": "DPoP",
                "id_token": id_token,
            }),
            headers: Vec::new(),
        }
    }

    fn decode_json_part(part: &str) -> Option<Value> {
        let bytes = base64url_decode(part)?;
        serde_json::from_slice(&bytes).ok()
    }

    fn find_header_end(buffer: &[u8]) -> Option<usize> {
        buffer.windows(4).position(|window| window == b"\r\n\r\n")
    }

    async fn read_http_request(
        stream: &mut tokio::net::TcpStream,
    ) -> Option<(String, HashMap<String, String>, Vec<u8>)> {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let read = stream.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(position) = find_header_end(&buffer) {
                break position;
            }
        };
        let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
        let mut lines = head.split("\r\n");
        let method = lines
            .next()
            .and_then(|line| line.split(' ').next())
            .unwrap_or("")
            .to_owned();
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
            }
        }
        let length: usize = headers
            .get("content-length")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let mut body = buffer[header_end + 4..].to_vec();
        while body.len() < length {
            let read = stream.read(&mut chunk).await.ok()?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read]);
        }
        Some((method, headers, body))
    }

    async fn serve_token_request(
        mut stream: tokio::net::TcpStream,
        state: Arc<EndpointState>,
    ) -> std::io::Result<()> {
        let Some((method, headers, body)) = read_http_request(&mut stream).await else {
            return Ok(());
        };
        if method != "POST" {
            return Ok(());
        }
        let params: HashMap<String, String> = url::form_urlencoded::parse(&body)
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        let dpop = headers.get("dpop").cloned().unwrap_or_default();
        let parts: Vec<&str> = dpop.split('.').collect();
        let proof_header = parts
            .first()
            .and_then(|part| decode_json_part(part))
            .unwrap_or(Value::Null);
        let proof_payload = parts
            .get(1)
            .and_then(|part| decode_json_part(part))
            .unwrap_or(Value::Null);
        let record = RecordedRequest {
            params,
            proof_header,
            proof_payload,
        };
        state
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(record.clone());
        let queued = state
            .replies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front();
        let reply = match queued {
            Some(QueuedReply::Fixed(reply)) => reply,
            Some(QueuedReply::Default { headers }) => {
                let mut reply = default_reply(&state, &record);
                reply.headers.extend(headers);
                reply
            }
            None => default_reply(&state, &record),
        };
        let body = reply.body.to_string();
        let mut response = format!(
            "HTTP/1.1 {} Token endpoint\r\ncontent-type: application/json\r\n",
            reply.status
        );
        for (name, value) in &reply.headers {
            response.push_str(&format!("{name}: {value}\r\n"));
        }
        response.push_str(&format!(
            "content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        ));
        stream.write_all(response.as_bytes()).await?;
        let _ = stream.shutdown().await;
        Ok(())
    }

    impl MockTokenEndpoint {
        async fn start() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind token endpoint");
            let port = listener.local_addr().expect("address").port();
            let state = Arc::new(EndpointState {
                requests: Mutex::new(Vec::new()),
                replies: Mutex::new(VecDeque::new()),
                nonce: Mutex::new(String::new()),
                scope: Mutex::new(GOOGLE_PER_USER_QUOTA_SCOPES.to_owned()),
                issued: AtomicUsize::new(0),
            });
            let driver = state.clone();
            let task = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let state = driver.clone();
                    tokio::spawn(async move {
                        let _ = serve_token_request(stream, state).await;
                    });
                }
            });
            Self {
                url: format!("http://127.0.0.1:{port}/token"),
                state,
                task,
            }
        }

        fn push_fixed(&self, status: u16, body: Value, headers: &[(&str, &str)]) {
            self.state
                .replies
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push_back(QueuedReply::Fixed(TokenReply {
                    status,
                    body,
                    headers: headers
                        .iter()
                        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                        .collect(),
                }));
        }

        fn push_default(&self, headers: &[(&str, &str)]) {
            self.state
                .replies
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push_back(QueuedReply::Default {
                    headers: headers
                        .iter()
                        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                        .collect(),
                });
        }

        fn set_nonce(&self, nonce: &str) {
            *self
                .state
                .nonce
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = nonce.to_owned();
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.state
                .requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    struct DriveInteraction {
        signal: AbortSignal,
        events: Mutex<Vec<AuthEvent>>,
        auth_url_changed: watch::Sender<Option<String>>,
    }

    impl DriveInteraction {
        fn new() -> Arc<Self> {
            let (auth_url_changed, _) = watch::channel::<Option<String>>(None);
            Arc::new(Self {
                signal: AbortController::new().signal(),
                events: Mutex::new(Vec::new()),
                auth_url_changed,
            })
        }

        fn auth_url_signal(&self) -> watch::Receiver<Option<String>> {
            self.auth_url_changed.subscribe()
        }
    }

    #[async_trait]
    impl AuthInteraction for DriveInteraction {
        fn signal(&self) -> Option<AbortSignal> {
            Some(self.signal.clone())
        }

        async fn prompt(&self, prompt: AuthPrompt) -> anyhow::Result<String> {
            if let Some(signal) = prompt.signal {
                signal.cancelled().await;
            }
            anyhow::bail!("closed")
        }

        fn notify(&self, event: AuthEvent) {
            if let AuthEvent::AuthUrl { url, .. } = &event {
                let _ = self.auth_url_changed.send_replace(Some(url.clone()));
            }
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(event);
        }
    }

    struct TestFlow {
        token: MockTokenEndpoint,
        oauth: Arc<dyn OAuthAuth>,
    }

    async fn test_flow() -> TestFlow {
        let token = MockTokenEndpoint::start().await;
        let keyring = Arc::new(FakeKeyring::default());
        let clock = Arc::new(AtomicU64::new(START_MS as u64));
        let clock_for_now = clock.clone();
        let oauth = create_google_per_user_quota_oauth(GooglePerUserQuotaOAuthOptions {
            client: GooglePerUserQuotaClient {
                client_id: CLIENT_ID.to_owned(),
                client_secret: CLIENT_SECRET.to_owned(),
            },
            secret_store: keyring,
            endpoints: GooglePerUserQuotaEndpoints {
                authorize_url: "https://accounts.example.invalid/auth".to_owned(),
                token_url: token.url.clone(),
            },
            now: Some(Arc::new(move || {
                clock_for_now.load(Ordering::SeqCst) as f64
            })),
        });
        TestFlow { token, oauth }
    }

    async fn callback_get(authorize: &url::Url, params: &[(&str, &str)]) -> u16 {
        let redirect_uri = authorize
            .query_pairs()
            .find(|(key, _)| key.as_ref() == "redirect_uri")
            .map(|(_, value)| value.into_owned())
            .expect("redirect_uri");
        let mut url = url::Url::parse(&redirect_uri).expect("redirect url");
        {
            let mut pairs = url.query_pairs_mut();
            for (key, value) in params {
                pairs.append_pair(key, value);
            }
        }
        let host = url.host_str().unwrap_or("127.0.0.1").to_owned();
        let port = url.port().unwrap_or(80);
        let mut stream = tokio::net::TcpStream::connect((host.as_str(), port))
            .await
            .expect("connect callback");
        let target = format!("{}?{}", url.path(), url.query().unwrap_or_default());
        let request =
            format!("GET {target} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write callback request");
        let mut response = Vec::new();
        let _ = stream.read_to_end(&mut response).await;
        String::from_utf8_lossy(&response)
            .lines()
            .next()
            .and_then(|line| line.split(' ').nth(1))
            .and_then(|status| status.parse().ok())
            .unwrap_or(0)
    }

    async fn sign_in(flow: &TestFlow) -> OAuthCredential {
        let interaction = DriveInteraction::new();
        let provider_interaction =
            ProviderAuthInteraction::new(interaction.signal.clone(), interaction.clone());
        let mut auth_url_signal = interaction.auth_url_signal();
        let login = flow.oauth.login(&provider_interaction);
        tokio::pin!(login);
        tokio::time::timeout(Duration::from_secs(10), async {
            let raw_url = tokio::select! {
                changed = auth_url_signal.changed() => {
                    changed.expect("auth url watch");
                    auth_url_signal.borrow().clone().expect("auth url")
                }
                result = &mut login => {
                    match result {
                        Ok(_) => panic!("sign-in completed before the auth URL"),
                        Err(error) => panic!("sign-in failed before the auth URL: {error}"),
                    }
                }
            };
            let authorize = url::Url::parse(&raw_url).expect("authorize url");
            let nonce = authorize
                .query_pairs()
                .find(|(key, _)| key.as_ref() == "nonce")
                .map(|(_, value)| value.into_owned())
                .unwrap_or_default();
            flow.token.set_nonce(&nonce);
            let state = authorize
                .query_pairs()
                .find(|(key, _)| key.as_ref() == "state")
                .map(|(_, value)| value.into_owned())
                .expect("state");
            let status =
                callback_get(&authorize, &[("code", "auth-code-1"), ("state", &state)]).await;
            assert_eq!(status, 200);
            login.await.expect("sign in")
        })
        .await
        .expect("bounded sign in")
    }

    #[tokio::test]
    async fn sends_the_nonce_from_a_successful_exchange_with_the_first_refresh() {
        let flow = test_flow().await;
        flow.token.push_default(&[("DPoP-Nonce", "exchange-nonce")]);
        let credential = sign_in(&flow).await;
        flow.oauth
            .refresh(&credential, &AbortController::new().signal())
            .await
            .expect("refresh");
        let requests = flow.token.requests();
        assert_eq!(requests.len(), 2);
        let refresh = requests.last().expect("refresh request");
        assert_eq!(
            refresh.params.get("grant_type").map(String::as_str),
            Some("refresh_token")
        );
        assert_eq!(
            refresh.proof_header.get("alg").and_then(Value::as_str),
            Some("ES256")
        );
        assert_eq!(
            refresh.proof_payload.get("nonce").and_then(Value::as_str),
            Some("exchange-nonce")
        );
    }

    #[tokio::test]
    async fn sends_the_exchange_challenge_nonce_with_the_first_refresh() {
        let flow = test_flow().await;
        flow.token.push_fixed(
            400,
            json!({ "error": "use_dpop_nonce" }),
            &[("DPoP-Nonce", "challenge-nonce")],
        );
        flow.token.push_default(&[("DPoP-Nonce", "exchange-nonce")]);
        let credential = sign_in(&flow).await;
        flow.oauth
            .refresh(&credential, &AbortController::new().signal())
            .await
            .expect("refresh");
        let requests = flow.token.requests();
        assert_eq!(requests.len(), 3);
        let refresh = requests.last().expect("refresh request");
        assert_eq!(
            refresh.params.get("grant_type").map(String::as_str),
            Some("refresh_token")
        );
        assert_eq!(
            refresh.proof_payload.get("nonce").and_then(Value::as_str),
            Some("exchange-nonce")
        );
    }
}
