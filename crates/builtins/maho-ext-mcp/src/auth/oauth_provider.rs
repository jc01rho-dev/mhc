use super::{
    oauth::OAuthRequestError,
    oauth_errors::{OAuthFailureKind, OAuthFlowError},
    token_store::{McpAuthorizationFlow, McpStoredAuth, McpTokenStore, TokenStoreError},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
/// A token is refreshed shortly before it expires: a tenth of its lifetime, at most a minute, so a freshly issued
/// short-lived token is never stale and does not cost a discovery and a refresh-token rotation on every call
/// (senpi#7859).
pub const MAX_REFRESH_LEEWAY_MS: f64 = 60_000.0;
/// A record written before `obtained_at` was stored has no measurable lifetime and gets this leeway.
pub const UNKNOWN_LIFETIME_LEEWAY_MS: f64 = 30_000.0;
pub type McpRedirectHandler = std::sync::Arc<
    dyn Fn(
            url::Url,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), ProviderError>> + Send>>
        + Send
        + Sync,
>;
#[derive(Clone, Serialize, Deserialize)]
pub struct OAuthTokens {
    pub access_token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    pub token_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<f64>,
    /// The scope the authorization server granted (senpi#7859 `scope`): normalized when stored, so a scope
    /// change is part of the grant binding a refresh inherits or drops.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}
/// Whether a registration names `redirect` among its `redirect_uris` (upstream `registrationNamesRedirect`): a flow
/// in flight reuses the registration it staged for its own redirect URI, never another client's (senpi#6339).
fn registration_names_redirect(info: &Value, redirect: Option<&str>) -> bool {
    let Some(redirect) = redirect else {
        return false;
    };
    info.get("redirect_uris")
        .and_then(Value::as_array)
        .is_some_and(|uris| {
            uris.iter()
                .filter_map(Value::as_str)
                .any(|uri| uri == redirect)
        })
}

pub fn token_expires_at(tokens: &OAuthTokens, now: f64) -> Option<f64> {
    tokens.expires_in.map(|s| now + s * 1000.0)
}
pub fn scope_normalized(scope: Option<&str>) -> Option<String> {
    let scope = scope?;
    if scope.is_empty()
        || scope
            .chars()
            .any(|character| !character.is_ascii() || character.is_control())
    {
        return None;
    }
    let mut parts: Vec<&str> = scope.split(' ').filter(|part| !part.is_empty()).collect();
    parts.sort_unstable();
    parts.dedup();
    (!parts.is_empty()).then(|| parts.join(" "))
}

pub fn stored_auth_to_tokens(record: Option<&McpStoredAuth>, now: f64) -> Option<OAuthTokens> {
    let record = record?;
    let access = record.access_token.as_ref().filter(|s| !s.is_empty())?;
    // senpi#2940: an unattributed refresh token is withheld; it would be posted to whichever server is discovered.
    let refresh_token = record.issuer.as_ref().and(record.refresh_token.clone());
    Some(OAuthTokens {
        access_token: access.clone(),
        refresh_token,
        token_type: "Bearer".into(),
        scope: record.scope.clone(),
        expires_in: record
            .expires_at
            .map(|t| ((t - now) / 1000.0).ceil().max(0.0)),
    })
}
pub fn merge_tokens_into_stored_auth(
    current: Option<McpStoredAuth>,
    tokens: &OAuthTokens,
    server_url: &str,
    now: f64,
    issuer: Option<&str>,
) -> McpStoredAuth {
    let mut next = current.unwrap_or_default();
    next.access_token = Some(tokens.access_token.clone());
    next.scope = scope_normalized(tokens.scope.as_deref());
    next.refresh_scope = next.scope.clone();
    next.authorization = None;
    if let Some(issuer) = issuer {
        next.issuer = Some(issuer.into());
    }
    next.resource
        .get_or_insert_with(|| super::oauth::normalize_resource_url(server_url));
    if let Some(refresh) = &tokens.refresh_token {
        next.refresh_token = Some(refresh.clone());
    }
    next.expires_at = token_expires_at(tokens, now);
    next.obtained_at = tokens.expires_in.map(|_| now);
    next
}
/// Runs a store operation on a blocking thread so the file lock waits there rather than on an async worker.
async fn spawn_store<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, TokenStoreError> + Send + 'static,
) -> Result<T, OAuthRequestError> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| OAuthRequestError::Invalid(error.to_string()))?
        .map_err(OAuthRequestError::from)
}
pub struct McpOAuthProvider {
    pub store: McpTokenStore,
    pub redirect_url: Option<String>,
    pub scopes: Option<Vec<String>>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub client_metadata_url: Option<String>,
    /// `oauth.clientRegistration`: `cimd` refuses a server without metadata-document support, `dcr` never uses the
    /// configured document.
    pub client_registration: Option<crate::config_schema::ClientRegistration>,
    /// This provider sends an authorize request for its own redirect URI (a sign-in command), so its registrations are
    /// staged: the signed-in client and its grant keep refreshing until the flow's code exchange succeeds
    /// (senpi#6339). A background connect or a refresh leaves this false and replaces the record as before.
    pub require_registered_redirect: bool,
    pub client_name: Option<String>,
    pub server_name: String,
    pub logger: Option<std::sync::Arc<std::sync::Mutex<crate::log::McpLogger>>>,
    pub on_redirect: Option<McpRedirectHandler>,
    expected_state: Option<String>,
    /// The PKCE verifier this provider instance authorized with (senpi#7827): every connect that meets a token-less
    /// 401 saves a verifier too, so the shared store slot is not the flow's own.
    flow_verifier: std::sync::Mutex<Option<String>>,
    /// The flow record this instance wrote, beside its verifier (senpi#7859).
    flow_record: std::sync::Mutex<Option<McpAuthorizationFlow>>,
    pub last_authorization_url: Option<url::Url>,
    pub require_https: bool,
    escalated_scopes: std::sync::Mutex<Vec<String>>,
}
#[derive(Clone, Copy)]
pub enum CredentialScope {
    All,
    Client,
    Tokens,
    Verifier,
    Discovery,
}
impl McpOAuthProvider {
    pub fn new(store: McpTokenStore) -> Self {
        Self {
            store,
            redirect_url: None,
            scopes: None,
            client_id: None,
            client_secret: None,
            client_metadata_url: None,
            client_registration: None,
            require_registered_redirect: false,
            client_name: None,
            server_name: String::new(),
            logger: None,
            on_redirect: None,
            expected_state: None,
            flow_verifier: std::sync::Mutex::new(None),
            flow_record: std::sync::Mutex::new(None),
            last_authorization_url: None,
            require_https: true,
            escalated_scopes: std::sync::Mutex::new(Vec::new()),
        }
    }
    /// Merges scopes demanded by a step-up challenge into the in-memory escalated set.
    pub fn escalate_scopes(&self, scopes: &[String]) {
        let mut current = self
            .escalated_scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let merged = super::challenge::merge_scopes(&current, scopes);
        *current = merged;
    }
    /// Configured scopes followed by escalated ones; `None` when both are empty.
    pub fn effective_scopes(&self) -> Option<Vec<String>> {
        let escalated = self
            .escalated_scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if self.scopes.is_none() && escalated.is_empty() {
            return None;
        }
        Some(super::challenge::merge_scopes(
            self.scopes.as_deref().unwrap_or(&[]),
            &escalated,
        ))
    }
    pub fn client_metadata(&self) -> Value {
        let mut value = json!({"redirect_uris":self.redirect_url.iter().collect::<Vec<_>>(),"grant_types":["authorization_code","refresh_token"],"response_types":["code"],"token_endpoint_auth_method":"none","client_name":self.client_name.as_deref().unwrap_or("mhc")});
        if let Some(scopes) = &self.scopes {
            value["scope"] = Value::String(scopes.join(" "));
        }
        // senpi#4194: loopback or custom-scheme redirects register a native client.
        if let Some(redirect) = self
            .redirect_url
            .as_deref()
            .and_then(|redirect| url::Url::parse(redirect).ok())
        {
            let native = !["http", "https"].contains(&redirect.scheme())
                || ["127.0.0.1", "localhost", "[::1]"]
                    .contains(&redirect.host_str().unwrap_or_default());
            value["application_type"] = Value::String(if native { "native" } else { "web" }.into());
        }
        value
    }
    pub fn state(&mut self) -> Result<String, getrandom::Error> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes)?;
        let state = URL_SAFE_NO_PAD.encode(bytes);
        self.expected_state = Some(state.clone());
        Ok(state)
    }
    // Single-use CSRF check: the expected state is spent only by the answer that carries it. Any other state is
    // discarded and leaves the sign-in waiting for its own answer (spec 2026-07-28 security considerations).
    pub fn consume_state(&mut self, candidate: Option<&str>) -> bool {
        let expected = self.expected_state.as_deref();
        if expected.is_none() || expected != candidate {
            return false;
        }
        self.expected_state = None;
        true
    }
    /// Upstream `selectClient`: a configured client wins; `cimd` refuses a server that does not support metadata
    /// documents (or a config without `clientMetadataUrl`); the document is used only where the server advertises
    /// support. `metadata` is the authorization server metadata of the discovery validated now; without it (no
    /// discovery yet) the configured document URL is the client id, as before `selectClient` existed.
    pub fn configured_client_information(
        &self,
        metadata: Option<&Value>,
    ) -> Result<Option<Value>, Box<OAuthFlowError>> {
        use crate::config_schema::ClientRegistration;
        if let Some(id) = &self.client_id {
            if self.client_secret.is_some() {
                let supported = metadata
                    .and_then(|m| m.get("token_endpoint_auth_methods_supported"))
                    .and_then(Value::as_array);
                if let Some(methods) = supported
                    && !methods.iter().any(|method| {
                        matches!(
                            method.as_str(),
                            Some("client_secret_basic" | "client_secret_post")
                        )
                    })
                {
                    return Err(Box::new(OAuthFlowError::needs_auth(
                        format!(
                            "MCP server {} authorization server accepts no client secret at its token endpoint.",
                            self.server_name
                        ),
                        Some(self.server_name.clone()),
                    )));
                }
            }
            return Ok(Some(self.client_with(id)));
        }
        if self.client_registration == Some(ClientRegistration::Cimd)
            && self.client_metadata_url.is_none()
        {
            return Err(Box::new(OAuthFlowError::needs_auth(
                format!(
                    "MCP server {} sets oauth.clientRegistration to cimd without oauth.clientMetadataUrl.",
                    self.server_name
                ),
                Some(self.server_name.clone()),
            )));
        }
        if self.client_registration == Some(ClientRegistration::Dcr) {
            return Ok(None);
        }
        let Some(document) = &self.client_metadata_url else {
            return Ok(None);
        };
        let Some(metadata) = metadata else {
            return Ok(Some(self.client_with(document)));
        };
        let document_supported = metadata
            .get("client_id_metadata_document_supported")
            .and_then(Value::as_bool)
            == Some(true);
        if document_supported {
            return Ok(Some(self.client_with(document)));
        }
        if self.client_registration == Some(ClientRegistration::Cimd) {
            return Err(Box::new(OAuthFlowError::needs_auth(
                format!(
                    "MCP server {} authorization server does not support client metadata documents (oauth.clientRegistration is cimd).",
                    self.server_name
                ),
                Some(self.server_name.clone()),
            )));
        }
        Ok(None)
    }
    /// Whether a registration names `redirect` among its `redirect_uris`; a registration that names none cannot be
    /// the flow's (upstream `registrationNamesRedirect`).
    fn client_with(&self, id: &str) -> Value {
        Self::with_configured_secret(json!({ "client_id": id }), self.client_secret.as_deref())
    }
    /// A configured secret wins over a stored one; every other field of the record (a dynamic registration's
    /// `token_endpoint_auth_method`, `issuer`, ...) survives untouched.
    fn with_configured_secret(mut info: Value, secret: Option<&str>) -> Value {
        if let (Some(secret), Some(object)) = (secret, info.as_object_mut()) {
            object.insert("client_secret".into(), Value::String(secret.into()));
        }
        info
    }
    /// The client to authenticate as against the authorization server whose metadata was discovered: the
    /// configured client (`configured_client_information`), else the stored registration.
    pub fn client_information_for_metadata(
        &self,
        metadata: Option<&Value>,
    ) -> Result<Option<Value>, Box<OAuthFlowError>> {
        if let Some(info) = self.configured_client_information(metadata)? {
            return Ok(Some(info));
        }
        Ok(self
            .store
            .read()
            .map_err(|error| Box::new(OAuthFlowError::from_token_store(error)))?
            .and_then(|r| r.client_info)
            .map(|info| Self::with_configured_secret(info, self.client_secret.as_deref())))
    }
    /// `client_information_for_metadata` with the stored-record read on a blocking thread: it may wait on the
    /// legacy migration lock.
    pub async fn client_information_async(
        &self,
        metadata: &Value,
    ) -> Result<Option<Value>, OAuthRequestError> {
        // A flow in flight uses the registration staged for its own redirect URI (senpi#6339): the signed-in client
        // may not name it, and using that one would redeem a code issued to the staged client — a configured id for
        // this run must not mask the staged one either.
        if self.flow_in_flight() {
            let store = self.store.clone();
            let redirect = self.redirect_url.clone();
            if let Some(staged) = spawn_store(move || {
                Ok(store.read()?.and_then(|record| {
                    record
                        .pending_client_info
                        .clone()
                        .filter(|info| registration_names_redirect(info, redirect.as_deref()))
                }))
            })
            .await?
            {
                return Ok(Some(staged));
            }
        }
        if let Some(info) = self
            .configured_client_information(Some(metadata))
            .map_err(OAuthRequestError::Flow)?
        {
            return Ok(Some(info));
        }
        let store = self.store.clone();
        let secret = self.client_secret.clone();
        spawn_store(move || {
            Ok(store
                .read()?
                .and_then(|r| r.client_info)
                .map(|info| Self::with_configured_secret(info, secret.as_deref())))
        })
        .await
    }
    /// Persists a registration stamped with the validated issuer that registered it (senpi#4194). A flow in flight
    /// that registers a client for its own redirect URI stages it (senpi#6339): the signed-in client and its grant are
    /// left alone until that flow's code exchange succeeds, so an abandoned or failed sign-in costs nothing.
    pub fn save_client_information(
        &self,
        info: Value,
        issuer: Option<&str>,
    ) -> Result<(), TokenStoreError> {
        Self::save_client_information_in(&self.store, info, issuer, self.flow_in_flight())
    }
    /// The client to refresh with, staged-or-stored read from `record` (upstream grantForFlow's counterpart):
    /// a staged client's flow uses its staged registration, another provider uses the signed-in client.
    pub fn client_information_from_store(
        &self,
        metadata: Option<&Value>,
        record: Option<&McpStoredAuth>,
    ) -> Result<Option<Value>, Box<OAuthFlowError>> {
        if self.flow_in_flight() {
            if let Some(staged) = record.and_then(|record| {
                record
                    .pending_client_info
                    .clone()
                    .filter(|info| registration_names_redirect(info, self.redirect_url.as_deref()))
            }) {
                return Ok(Some(staged));
            }
        }
        if let Some(info) = self.configured_client_information(metadata)? {
            return Ok(Some(info));
        }
        Ok(record
            .and_then(|record| record.client_info.clone())
            .map(|info| Self::with_configured_secret(info, self.client_secret.as_deref())))
    }

    /// The record a successful refresh commits (senpi#7859 withGrantAuthorization, shortened to the parts this
    /// port models): the new grant replaces scope and authorization, the refresh scope carries forward when the
    /// response names none, and a predecessor from another registration or authorization cannot donate its
    /// refresh token to the new grant.
    pub fn with_grant_authorization(
        mut record: McpStoredAuth,
        previous: Option<&McpStoredAuth>,
        issuer: &str,
    ) -> McpStoredAuth {
        // The new grant establishes its own proof; only the predecessor's refresh token can carry over, and only
        // when the predecessor is the same grant (issuer, authorization id, scope and refresh scope all agree).
        let donor = previous.filter(|previous| {
            previous.issuer.as_deref() == Some(issuer)
                && previous.authorization == record.authorization
                && previous.scope == record.scope
                && previous.refresh_scope == record.refresh_scope
        });
        if record.refresh_token.is_none() {
            record.refresh_token = donor.and_then(|previous| previous.refresh_token.clone());
        }
        record.scope = record
            .scope
            .clone()
            .or_else(|| donor.and_then(|previous| previous.scope.clone()));
        record.refresh_scope = record
            .refresh_scope
            .clone()
            .or_else(|| donor.and_then(|previous| previous.refresh_scope.clone()));
        record.authorization = getrandom::getrandom(&mut [0u8; 16]).ok().map(|bytes| {
            serde_json::json!({
                "id": bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
                "issuer": issuer,
            })
        });
        record
    }

    /// Whether this provider's flow runs on its staged registration (senpi#6339): the signed-in client's
    /// tokens are another flow's and are never presented under the staged client.
    pub fn is_staged_flow(&self, staged: &Option<Value>) -> bool {
        staged
            .as_ref()
            .is_some_and(|info| registration_names_redirect(info, self.redirect_url.as_deref()))
    }

    /// The grant this flow may present (upstream `grantForFlow`, senpi#6339): a staged client's flow has no
    /// grant, so its refresh token is withheld; the signed-in client's refresh token is another grant's and is
    /// never presented under the staged client.
    pub fn grant_for_flow(&self, record: &McpStoredAuth, staged: &Option<Value>) -> McpStoredAuth {
        if self.is_staged_flow(staged) {
            let mut grant = record.clone();
            grant.refresh_token = None;
            grant
        } else {
            record.clone()
        }
    }

    /// `save_client_information` on a blocking thread: the store update waits on the file lock.
    pub async fn save_client_information_async(
        &self,
        info: Value,
        issuer: Option<&str>,
    ) -> Result<(), OAuthRequestError> {
        let store = self.store.clone();
        let issuer = issuer.map(str::to_owned);
        let staged = self.flow_in_flight();
        spawn_store(move || {
            Self::save_client_information_in(&store, info, issuer.as_deref(), staged)
        })
        .await
    }
    /// Whether this provider started an authorization flow that stages its registration (senpi#6339).
    fn flow_in_flight(&self) -> bool {
        self.require_registered_redirect
    }

    fn save_client_information_in(
        store: &McpTokenStore,
        mut info: Value,
        issuer: Option<&str>,
        staged: bool,
    ) -> Result<(), TokenStoreError> {
        let issuer = issuer.map(str::to_owned).or_else(|| {
            info.get("issuer")
                .and_then(Value::as_str)
                .map(super::oauth_issuer::canonical_authorization_server_issuer)
        });
        if let (Some(issuer), Some(object)) = (issuer, info.as_object_mut()) {
            object.insert("issuer".into(), Value::String(issuer));
        }
        store.update(|r| {
            let mut next = r.unwrap_or_default();
            let replaced = next
                .client_info
                .as_ref()
                .and_then(|info| info.get("client_id"))
                .and_then(Value::as_str)
                .is_some_and(|signed_in| {
                    info.get("client_id").and_then(Value::as_str) != Some(signed_in)
                });
            if staged && replaced {
                next.pending_client_info = Some(info);
            } else {
                // A client the signed-in grant already names keeps the document it was registered with; the
                // caller-supplied value may carry less (a bare `client_id`), and refreshing with it would drop
                // the registration's other fields (senpi#6339).
                let installed = if replaced || next.client_info.is_none() {
                    info
                } else {
                    next.client_info.take().unwrap_or(info)
                };
                next.client_info = Some(installed);
            }
            Some(next)
        })?;
        Ok(())
    }
    /// Binds stored credentials to the authorization server discovery validated now (upstream `saveDiscoveryState`):
    /// credentials stamped for another issuer are dropped, and a registration that cannot be attributed is never
    /// sent to the server discovered now.
    pub fn bind_issuer(&self, issuer: &str) -> Result<(), TokenStoreError> {
        Self::bind_issuer_in(&self.store, issuer)
    }
    /// `bind_issuer` on a blocking thread: the store update waits on the file lock.
    pub async fn bind_issuer_async(&self, issuer: &str) -> Result<(), OAuthRequestError> {
        let store = self.store.clone();
        let issuer = issuer.to_owned();
        spawn_store(move || Self::bind_issuer_in(&store, &issuer)).await
    }
    fn bind_issuer_in(store: &McpTokenStore, issuer: &str) -> Result<(), TokenStoreError> {
        store.update(|current| {
            let mut next = current?;
            // senpi#2940 `freezeGrantAttribution`: discovery made now never attributes an existing grant, so an
            // unattributed grant loses its refresh token instead of being sent to the server discovered now.
            if next.issuer.is_none()
                && (next.access_token.is_some() || next.refresh_token.is_some())
            {
                next.refresh_token = None;
            }
            if !super::oauth_issuer::credentials_match_issuer(Some(&next), issuer) {
                return None;
            }
            let client_issuer = next
                .client_info
                .as_ref()
                .and_then(|info| info.get("issuer"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| next.issuer.clone());
            next.client_info = match (client_issuer, next.client_info.take()) {
                (Some(_), Some(mut info)) => {
                    if let Some(object) = info.as_object_mut() {
                        object.insert("issuer".into(), Value::String(issuer.into()));
                    }
                    Some(info)
                }
                _ => None,
            };
            Some(next)
        })?;
        Ok(())
    }
    pub fn tokens(&self, now: f64) -> Result<Option<OAuthTokens>, TokenStoreError> {
        Ok(stored_auth_to_tokens(self.store.read()?.as_ref(), now))
    }
    /// `tokens` on a blocking thread: the stored-record read may wait on the legacy migration lock.
    pub async fn tokens_async(&self, now: f64) -> Result<Option<OAuthTokens>, OAuthRequestError> {
        let store = self.store.clone();
        spawn_store(move || Ok(stored_auth_to_tokens(store.read()?.as_ref(), now))).await
    }
    pub fn save_tokens(&self, tokens: &OAuthTokens, now: f64) -> Result<(), TokenStoreError> {
        self.save_tokens_with_issuer(tokens, now, None)
    }
    /// `save_tokens` with the validated issuer stamped on the grant (senpi#4194).
    pub fn save_tokens_with_issuer(
        &self,
        tokens: &OAuthTokens,
        now: f64,
        issuer: Option<&str>,
    ) -> Result<(), TokenStoreError> {
        Self::save_tokens_with_issuer_in(&self.store, self.logger.as_deref(), tokens, now, issuer)
    }
    /// `save_tokens_with_issuer` on a blocking thread: the store update waits on the file lock.
    pub async fn save_tokens_with_issuer_async(
        &self,
        tokens: &OAuthTokens,
        now: f64,
        issuer: Option<&str>,
    ) -> Result<(), OAuthRequestError> {
        let store = self.store.clone();
        let logger = self.logger.clone();
        let tokens = tokens.clone();
        let issuer = issuer.map(str::to_owned);
        spawn_store(move || {
            Self::save_tokens_with_issuer_in(
                &store,
                logger.as_deref(),
                &tokens,
                now,
                issuer.as_deref(),
            )
        })
        .await
    }
    fn save_tokens_with_issuer_in(
        store: &McpTokenStore,
        logger: Option<&std::sync::Mutex<crate::log::McpLogger>>,
        tokens: &OAuthTokens,
        now: f64,
        issuer: Option<&str>,
    ) -> Result<(), TokenStoreError> {
        store.update(|r| {
            Some(merge_tokens_into_stored_auth(
                r,
                tokens,
                &store.server_url,
                now,
                issuer,
            ))
        })?;
        if let Some(logger) = logger {
            let _ = logger
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .log(
                    "info",
                    "oauth saveTokens",
                    Some(&json!({"token_fp":crate::log::fingerprint_secret(&tokens.access_token)})),
                    None,
                );
        }
        Ok(())
    }
    pub fn save_code_verifier(&self, verifier: &str) -> Result<(), TokenStoreError> {
        self.store.update(|r| {
            let mut next = r.unwrap_or_default();
            next.code_verifier = Some(verifier.into());
            Some(next)
        })?;
        Ok(())
    }
    /// `save_code_verifier` on a blocking thread: the store update waits on the file lock.
    pub async fn save_code_verifier_async(&self, verifier: &str) -> Result<(), OAuthRequestError> {
        *self
            .flow_verifier
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(verifier.to_owned());
        let store = self.store.clone();
        let verifier = verifier.to_owned();
        spawn_store(move || {
            store.update(|r| {
                let mut next = r.unwrap_or_default();
                next.code_verifier = Some(verifier);
                Some(next)
            })?;
            Ok(())
        })
        .await
    }
    /// Records the verifier together with the flow that redirected the user (senpi#7859), in one write: the answer
    /// is validated against, and redeemed at, the authorization server recorded here. The verifier is also kept on
    /// this instance, so a second flow's write never replaces the one this sign-in redeems with (senpi#7827).
    pub async fn save_code_verifier_flow(
        &self,
        verifier: String,
        flow: McpAuthorizationFlow,
    ) -> Result<(), OAuthRequestError> {
        *self
            .flow_verifier
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(verifier.clone());
        *self
            .flow_record
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(flow.clone());
        let store = self.store.clone();
        spawn_store(move || {
            store.update(|r| {
                let mut next = r.unwrap_or_default();
                next.code_verifier = Some(verifier);
                next.authorization_flow = Some(flow);
                Some(next)
            })?;
            Ok(())
        })
        .await
    }
    /// The flow this sign-in started with: this instance's record first, then the store's (senpi#7859).
    pub fn authorization_flow(&self) -> Option<McpAuthorizationFlow> {
        self.flow_record
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .or_else(|| {
                self.store
                    .read()
                    .ok()
                    .flatten()
                    .and_then(|record| record.authorization_flow)
            })
    }
    pub fn code_verifier(&self) -> Result<String, ProviderError> {
        self.store
            .read()?
            .and_then(|r| r.code_verifier)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ProviderError::OAuth(Box::new(OAuthFlowError::new(
                    OAuthFailureKind::NoVerifier,
                    format!(
                        "Missing PKCE code verifier for MCP server {}",
                        self.store.server_name
                    ),
                )))
            })
    }
    /// `code_verifier` on a blocking thread: the stored-record read may wait on the legacy
    /// migration lock.
    pub async fn code_verifier_async(&self) -> Result<String, OAuthRequestError> {
        let own = self
            .flow_verifier
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(verifier) = own.filter(|verifier| !verifier.is_empty()) {
            return Ok(verifier);
        }
        let store = self.store.clone();
        let server_name = self.store.server_name.clone();
        let stored = spawn_store(move || Ok(store.read()?.and_then(|r| r.code_verifier))).await?;
        stored.filter(|s| !s.is_empty()).ok_or_else(|| {
            ProviderError::OAuth(Box::new(OAuthFlowError::new(
                OAuthFailureKind::NoVerifier,
                format!("Missing PKCE code verifier for MCP server {server_name}"),
            )))
            .into()
        })
    }
    pub async fn redirect_to_authorization(
        &mut self,
        authorization_url: url::Url,
    ) -> Result<(), ProviderError> {
        self.last_authorization_url = Some(authorization_url.clone());
        if let Some(handler) = &self.on_redirect {
            handler(authorization_url).await?;
        }
        Ok(())
    }
    pub fn validate_resource_url(
        server_url: &str,
        resource: Option<&str>,
    ) -> Result<url::Url, url::ParseError> {
        url::Url::parse(resource.unwrap_or(server_url))
    }
    pub fn invalidate_credentials(&self, scope: CredentialScope) -> Result<(), TokenStoreError> {
        if matches!(scope, CredentialScope::All | CredentialScope::Verifier) {
            *self
                .flow_verifier
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            *self
                .flow_record
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
        // A staged client's failure never signs the existing login out (senpi#6339): the grant it would drop is
        // another flow's, which this flow never presented. Upstream reads the store first, so a flow whose staged
        // registration is not the one in force drops the signed-in client instead, not the staged one.
        if self.require_registered_redirect
            && matches!(
                scope,
                CredentialScope::All | CredentialScope::Client | CredentialScope::Tokens
            )
            && self.store.read()?.is_some_and(|record| {
                record.pending_client_info.as_ref().is_some_and(|info| {
                    registration_names_redirect(info, self.redirect_url.as_deref())
                })
            })
        {
            return Self::drop_staged_credentials_in(&self.store, scope);
        }
        Self::invalidate_credentials_in(&self.store, scope)
    }
    /// `invalidate_credentials` on a blocking thread: the store update waits on the file lock.
    pub async fn invalidate_credentials_async(
        &self,
        scope: CredentialScope,
    ) -> Result<(), OAuthRequestError> {
        if matches!(scope, CredentialScope::All | CredentialScope::Verifier) {
            *self
                .flow_verifier
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            *self
                .flow_record
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
        let store = self.store.clone();
        let redirect = self.redirect_url.clone();
        let must_staged = self.require_registered_redirect
            && matches!(
                scope,
                CredentialScope::All | CredentialScope::Client | CredentialScope::Tokens
            );
        spawn_store(move || {
            let staged_flow = must_staged
                && store.read()?.is_some_and(|record| {
                    record
                        .pending_client_info
                        .as_ref()
                        .is_some_and(|info| registration_names_redirect(info, redirect.as_deref()))
                });
            if staged_flow {
                Self::drop_staged_credentials_in(&store, scope)
            } else {
                Self::invalidate_credentials_in(&store, scope)
            }
        })
        .await
    }
    /// What a failed flow on a staged client may discard (senpi#6339): never the signed-in client or its grant. Its
    /// tokens are the signed-in client's, so Tokens keeps them; Client and All drop the staged client, and All its
    /// verifier and flow record too.
    fn drop_staged_credentials_in(
        store: &McpTokenStore,
        scope: CredentialScope,
    ) -> Result<(), TokenStoreError> {
        if matches!(scope, CredentialScope::Tokens) {
            return Ok(());
        }
        store.update(|current| {
            current.map(|mut next| {
                next.pending_client_info = None;
                if matches!(scope, CredentialScope::All) {
                    next.code_verifier = None;
                    next.authorization_flow = None;
                }
                next
            })
        })?;
        Ok(())
    }
    /// After this flow's code exchange succeeds, its staged client replaces the signed-in one, whose grant it replaces
    /// too (senpi#6339). Upstream promotes on save, so this also clears the replaced client's scope and authorization
    /// proof rather than carrying them to the staged client.
    pub async fn promote_staged_client(&self) -> Result<(), OAuthRequestError> {
        if !self.require_registered_redirect {
            return Ok(());
        }
        let store = self.store.clone();
        let redirect = self.redirect_url.clone();
        spawn_store(move || {
            store.update(|current| {
                current.map(|mut next| {
                    let staged_names_redirect = next
                        .pending_client_info
                        .as_ref()
                        .is_some_and(|info| registration_names_redirect(info, redirect.as_deref()));
                    if staged_names_redirect {
                        if let Some(staged) = next.pending_client_info.take() {
                            next.client_info = Some(staged);
                            next.refresh_token = None;
                            next.scope = None;
                            next.refresh_scope = None;
                            next.authorization = None;
                        }
                    }
                    next
                })
            })?;
            Ok(())
        })
        .await
    }
    fn invalidate_credentials_in(
        store: &McpTokenStore,
        scope: CredentialScope,
    ) -> Result<(), TokenStoreError> {
        if matches!(scope, CredentialScope::All) {
            return store.clear();
        }
        if matches!(scope, CredentialScope::Discovery) {
            super::oauth::reset_discovery_cache();
            return Ok(());
        }
        store.update(|current| {
            current.map(|mut next| {
                match scope {
                    CredentialScope::All => (),
                    CredentialScope::Tokens => {
                        next.access_token = None;
                        next.refresh_token = None;
                        next.expires_at = None;
                        next.obtained_at = None;
                        next.scope = None;
                        next.refresh_scope = None;
                        next.authorization = None;
                    }
                    CredentialScope::Client => {
                        next.client_info = None;
                        next.scope = None;
                        next.refresh_scope = None;
                        next.authorization = None;
                    }
                    CredentialScope::Verifier => {
                        next.code_verifier = None;
                        next.authorization_flow = None;
                    }
                    CredentialScope::Discovery => (),
                }
                next
            })
        })?;
        Ok(())
    }
}
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error(transparent)]
    Store(#[from] TokenStoreError),
    #[error(transparent)]
    OAuth(Box<OAuthFlowError>),
}
