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
}
/// Whether a registration is the client `wanted`.
pub fn names_client(info: &Value, wanted: &str) -> bool {
    info.get("client_id").and_then(Value::as_str) == Some(wanted)
}
/// The flow runs on a staged client (upstream `usesStagedRegistration`, senpi#6339): the signed-in client does not name
/// its redirect URI and the staged one does, so the signed-in client and its grant belong to another flow.
fn uses_staged_registration(record: &McpStoredAuth, redirect: Option<&str>) -> bool {
    let names = |info: &Option<Value>| {
        info.as_ref()
            .is_some_and(|info| registration_names_redirect(info, redirect))
    };
    !names(&record.client_info) && names(&record.pending_client_info)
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
pub fn stored_auth_to_tokens(record: Option<&McpStoredAuth>, now: f64) -> Option<OAuthTokens> {
    let record = record?;
    let access = record.access_token.as_ref().filter(|s| !s.is_empty())?;
    // senpi#2940: an unattributed refresh token is withheld; it would be posted to whichever server is discovered.
    let refresh_token = record.issuer.as_ref().and(record.refresh_token.clone());
    Some(OAuthTokens {
        access_token: access.clone(),
        refresh_token,
        token_type: "Bearer".into(),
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
    /// `oauth.authServerMetadataUrl`: an authorization server metadata document used instead of discovery
    /// (senpi#7855 D-13).
    pub auth_server_metadata_url: Option<String>,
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
            auth_server_metadata_url: None,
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
    /// The registration of the configured client `id`, carrying the configured secret.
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
    /// The client to authenticate as against the authorization server whose `metadata` was discovered: the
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
        // Upstream `selectClient`: a client this run configures (an id, or a metadata document) wins over every stored
        // registration, so a registration an abandoned sign-in left staged never masks it.
        if let Some(info) = self
            .configured_client_information(Some(metadata))
            .map_err(OAuthRequestError::Flow)?
        {
            return Ok(Some(info));
        }
        let store = self.store.clone();
        let secret = self.client_secret.clone();
        let redirect = self.redirect_url.clone();
        let in_flight = self.flow_in_flight();
        spawn_store(move || {
            let Some(record) = store.read()? else {
                return Ok(None);
            };
            // A flow that sends its own authorize request reuses only a registration naming its redirect URI
            // (upstream `registrationForFlow`, senpi#6327): the signed-in client, else the one staged for that
            // redirect. A signed-in client of another redirect is registered again and the new one is staged.
            let signed_in = record.client_info.filter(|info| {
                !in_flight || registration_names_redirect(info, redirect.as_deref())
            });
            let staged = record
                .pending_client_info
                .filter(|info| in_flight && registration_names_redirect(info, redirect.as_deref()));
            Ok(signed_in
                .or(staged)
                .map(|info| Self::with_configured_secret(info, secret.as_deref())))
        })
        .await
    }
    /// The registration whose `client_id` is `wanted`, among the staged one, the configured one and the signed-in
    /// one: a flow redeems its code with the client it authorized with (senpi#7859), whichever of them that is.
    pub fn client_named(
        &self,
        metadata: &Value,
        record: Option<&McpStoredAuth>,
        wanted: &str,
    ) -> Result<Option<Value>, Box<OAuthFlowError>> {
        // A configured client wins over a stale staged registration, exactly as
        // `client_information_async` does, so a configured secret and registration
        // policy are never bypassed by a leftover `pending_client_info`.
        if let Some(configured) = self
            .configured_client_information(Some(metadata))?
            .filter(|info| names_client(info, wanted))
        {
            return Ok(Some(configured));
        }
        if let Some(staged) = record
            .and_then(|record| record.pending_client_info.clone())
            .filter(|info| names_client(info, wanted))
        {
            return Ok(Some(Self::with_configured_secret(
                staged,
                self.client_secret.as_deref(),
            )));
        }
        Ok(record
            .and_then(|record| record.client_info.clone())
            .filter(|info| names_client(info, wanted))
            .map(|info| Self::with_configured_secret(info, self.client_secret.as_deref())))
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
                // A client the signed-in grant already names keeps the document it was registered with, and the
                // caller-supplied value is merged over it: a bare `client_id` adds nothing, while a refreshed secret
                // or issuer stamp lands (senpi#6339).
                let installed = match next.client_info.take() {
                    Some(mut existing) if !replaced => {
                        if let (Some(kept), Some(fresh)) =
                            (existing.as_object_mut(), info.as_object())
                        {
                            for (key, value) in fresh {
                                kept.insert(key.clone(), value.clone());
                            }
                        }
                        existing
                    }
                    _ => info,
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
        self.save_tokens_with_issuer(tokens, now, None, None)
    }
    /// `save_tokens` with the validated issuer stamped on the grant (senpi#4194) and, when the protected
    /// resource metadata named the resource, that string stamped verbatim (senpi#7875 D-04).
    pub fn save_tokens_with_issuer(
        &self,
        tokens: &OAuthTokens,
        now: f64,
        issuer: Option<&str>,
        resource: Option<&str>,
    ) -> Result<(), TokenStoreError> {
        Self::save_tokens_with_issuer_in(
            &self.store,
            self.logger.as_deref(),
            tokens,
            now,
            issuer,
            None,
            false,
            resource,
        )
    }
    /// `save_tokens_with_issuer` on a blocking thread: the store update waits on the file lock.
    pub async fn save_tokens_with_issuer_async(
        &self,
        tokens: &OAuthTokens,
        now: f64,
        issuer: Option<&str>,
        resource: Option<&str>,
    ) -> Result<(), OAuthRequestError> {
        let store = self.store.clone();
        let logger = self.logger.clone();
        let tokens = tokens.clone();
        let issuer = issuer.map(str::to_owned);
        let resource = resource.map(str::to_owned);
        spawn_store(move || {
            Self::save_tokens_with_issuer_in(
                &store,
                logger.as_deref(),
                &tokens,
                now,
                issuer.as_deref(),
                None,
                false,
                resource.as_deref(),
            )
        })
        .await
    }
    /// The tokens of a successful authorization-code exchange made with the client `exchanged_client_id`. When that
    /// client is the staged one it replaces the signed-in client in the same write that saves the tokens, and the
    /// replaced grant's refresh token goes with it (senpi#6339): a promotion that ran after the save would drop the
    /// refresh token this exchange just issued. When the flow named a resource, that string is stamped verbatim
    /// (senpi#7875 D-04).
    pub async fn save_exchanged_tokens_async(
        &self,
        tokens: &OAuthTokens,
        now: f64,
        issuer: Option<&str>,
        exchanged_client_info: Value,
        exchanged_staged: bool,
        resource: Option<&str>,
    ) -> Result<(), OAuthRequestError> {
        let store = self.store.clone();
        let logger = self.logger.clone();
        let tokens = tokens.clone();
        let issuer = issuer.map(str::to_owned);
        let exchanged = exchanged_client_info;
        let staged = exchanged_staged;
        let resource = resource.map(str::to_owned);
        spawn_store(move || {
            Self::save_tokens_with_issuer_in(
                &store,
                logger.as_deref(),
                &tokens,
                now,
                issuer.as_deref(),
                Some(exchanged),
                staged,
                resource.as_deref(),
            )
        })
        .await
    }
    #[allow(clippy::too_many_arguments)]
    fn save_tokens_with_issuer_in(
        store: &McpTokenStore,
        logger: Option<&std::sync::Mutex<crate::log::McpLogger>>,
        tokens: &OAuthTokens,
        now: f64,
        issuer: Option<&str>,
        exchanged_client_info: Option<Value>,
        exchanged_staged: bool,
        resource: Option<&str>,
    ) -> Result<(), TokenStoreError> {
        store.update(|r| {
            let mut current = r;
            if let Some(exchanged) = exchanged_client_info.as_ref() {
                let exchanged_id = exchanged.get("client_id").and_then(Value::as_str);
                if let Some(record) = current.as_mut() {
                    // (a) A grant issued to another client must never keep the previous
                    // client's refresh token: clear it whenever the client differs.
                    let existing_id = record
                        .client_info
                        .as_ref()
                        .and_then(|info| info.get("client_id"))
                        .and_then(Value::as_str);
                    if existing_id != exchanged_id {
                        record.refresh_token = None;
                    }
                    // (b) A staged exchange promotes the staged client to the signed-in
                    // slot, but only that flow's client_info is written; a concurrent
                    // staging is preserved by clearing pending only when it still names
                    // the same client.
                    if exchanged_staged {
                        record.client_info = Some(exchanged.clone());
                        if record
                            .pending_client_info
                            .as_ref()
                            .and_then(|info| info.get("client_id"))
                            .and_then(Value::as_str)
                            == exchanged_id
                        {
                            record.pending_client_info = None;
                        }
                    }
                }
            }
            let mut next =
                merge_tokens_into_stored_auth(current, tokens, &store.server_url, now, issuer);
            if let Some(resource) = resource {
                next.resource = Some(resource.to_owned());
            }
            Some(next)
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
    /// Records the verifier together with the `resource` the authorization request carried (senpi#7875 D-04), in one
    /// write: the code exchange sends that value back unchanged.
    pub async fn save_code_verifier_and_resource_async(
        &self,
        verifier: &str,
        resource: &str,
    ) -> Result<(), OAuthRequestError> {
        let store = self.store.clone();
        let verifier = verifier.to_owned();
        let resource = resource.to_owned();
        spawn_store(move || {
            store.update(|record| {
                let mut next = record.unwrap_or_default();
                next.code_verifier = Some(verifier);
                next.authorization_resource = Some(resource);
                Some(next)
            })?;
            Ok(())
        })
        .await
    }
    /// `save_code_verifier` on a blocking thread: the store update waits on the file lock.
    pub async fn save_code_verifier_async(&self, verifier: &str) -> Result<(), OAuthRequestError> {
        let store = self.store.clone();
        let stored = verifier.to_owned();
        spawn_store(move || {
            store.update(|r| {
                let mut next = r.unwrap_or_default();
                next.code_verifier = Some(stored);
                Some(next)
            })?;
            Ok(())
        })
        .await?;
        // The instance remembers its verifier only once the store holds it, so a failed write leaves nothing behind.
        *self
            .flow_verifier
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(verifier.to_owned());
        Ok(())
    }
    /// Records the verifier together with the flow that redirected the user (senpi#7859), in one write: the answer
    /// is validated against, and redeemed at, the authorization server recorded here. The verifier is also kept on
    /// this instance, so a second flow's write never replaces the one this sign-in redeems with (senpi#7827).
    pub async fn save_code_verifier_flow(
        &self,
        verifier: String,
        flow: McpAuthorizationFlow,
    ) -> Result<(), OAuthRequestError> {
        let store = self.store.clone();
        let stored_verifier = verifier.clone();
        let stored_flow = flow.clone();
        spawn_store(move || {
            store.update(|r| {
                let mut next = r.unwrap_or_default();
                next.code_verifier = Some(stored_verifier);
                next.authorization_resource = Some(stored_flow.resource.clone());
                next.authorization_flow = Some(stored_flow);
                Some(next)
            })?;
            Ok(())
        })
        .await?;
        // The instance remembers its verifier and flow only once the store holds them, so a failed write leaves
        // nothing behind.
        *self
            .flow_verifier
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(verifier);
        *self
            .flow_record
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(flow);
        Ok(())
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
    /// `authorization_flow` with the store read on a blocking thread and its failure reported: an unreadable store is
    /// not "no record of the sign-in" (senpi#7859).
    pub async fn authorization_flow_async(
        &self,
    ) -> Result<Option<McpAuthorizationFlow>, OAuthRequestError> {
        let own = self
            .flow_record
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if own.is_some() {
            return Ok(own);
        }
        let store = self.store.clone();
        spawn_store(move || Ok(store.read()?.and_then(|record| record.authorization_flow))).await
    }
    pub fn code_verifier(&self) -> Result<String, ProviderError> {
        let own = self
            .flow_verifier
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(verifier) = own.filter(|verifier| !verifier.is_empty()) {
            return Ok(verifier);
        }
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
        let own_verifier = self
            .flow_verifier
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Self::invalidate_credentials_in(
            &self.store,
            scope,
            own_verifier.as_deref(),
            self.require_registered_redirect
                .then_some(self.redirect_url.as_deref()),
        )?;
        // Memory state is spent only after the store write succeeds, so a failed write can be retried.
        if matches!(scope, CredentialScope::All | CredentialScope::Verifier)
            && let Some(verifier) = own_verifier.as_deref()
        {
            let mut flow_verifier = self
                .flow_verifier
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if flow_verifier.as_deref() == Some(verifier) {
                *flow_verifier = None;
                *self
                    .flow_record
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }
        }
        Ok(())
    }
    /// `invalidate_credentials` on a blocking thread: the store update waits on the file lock.
    pub async fn invalidate_credentials_async(
        &self,
        scope: CredentialScope,
    ) -> Result<(), OAuthRequestError> {
        let own_verifier = self
            .flow_verifier
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let own_for_store = own_verifier.clone();
        let store = self.store.clone();
        let staging = self
            .require_registered_redirect
            .then(|| self.redirect_url.clone());
        spawn_store(move || {
            Self::invalidate_credentials_in(
                &store,
                scope,
                own_for_store.as_deref(),
                staging.as_ref().map(Option::as_deref),
            )
        })
        .await?;
        if matches!(scope, CredentialScope::All | CredentialScope::Verifier)
            && let Some(verifier) = own_verifier.as_deref()
        {
            let mut flow_verifier = self
                .flow_verifier
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if flow_verifier.as_deref() == Some(verifier) {
                *flow_verifier = None;
                *self
                    .flow_record
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }
        }
        Ok(())
    }
    /// Like `invalidate_credentials_async`, but the store's copy is cleared only when it matches `verifier`
    /// (senpi#7827): a finisher that holds no in-memory flow state must not delete a verifier another flow stored.
    pub async fn invalidate_credentials_async_with_verifier(
        &self,
        scope: CredentialScope,
        verifier: Option<&str>,
    ) -> Result<(), OAuthRequestError> {
        let own_verifier = self
            .flow_verifier
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // The verifier actually used for the owns-check: the caller's when supplied, else this instance's.
        let used = verifier.map(str::to_owned).or(own_verifier.clone());
        let used_for_store = used.clone();
        let store = self.store.clone();
        let staging = self
            .require_registered_redirect
            .then(|| self.redirect_url.clone());
        spawn_store(move || {
            Self::invalidate_credentials_in(
                &store,
                scope,
                used_for_store.as_deref(),
                staging.as_ref().map(Option::as_deref),
            )
        })
        .await?;
        if matches!(scope, CredentialScope::All | CredentialScope::Verifier)
            && own_verifier.is_some()
            && own_verifier.as_deref() == used.as_deref()
        {
            let mut flow_verifier = self
                .flow_verifier
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if flow_verifier.as_deref() == used.as_deref() {
                *flow_verifier = None;
                *self
                    .flow_record
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }
        }
        Ok(())
    }
    /// The authorization server refused the client `client_id` itself: that registration is dropped - the staged one
    /// when it is the refused client, the signed-in one when it is - in one store update, so a refusal never costs a
    /// different client's registration (senpi#6339).
    pub async fn drop_refused_client_async(
        &self,
        client_id: &str,
    ) -> Result<(), OAuthRequestError> {
        let store = self.store.clone();
        let refused = client_id.to_owned();
        spawn_store(move || {
            store.update(|current| {
                current.map(|mut next| {
                    if next
                        .pending_client_info
                        .as_ref()
                        .is_some_and(|info| names_client(info, &refused))
                    {
                        next.pending_client_info = None;
                    }
                    if next
                        .client_info
                        .as_ref()
                        .is_some_and(|info| names_client(info, &refused))
                    {
                        next.client_info = None;
                    }
                    next
                })
            })?;
            Ok(())
        })
        .await
    }
    /// Whether the verifier stored in `record` is the caller's own, or the caller holds none (senpi#7827).
    fn owns_stored_flow(record: &McpStoredAuth, own_verifier: Option<&str>) -> bool {
        own_verifier.is_none() || record.code_verifier.as_deref() == own_verifier
    }
    /// `staging` is `Some(redirect)` when this provider's flow stages its registrations. A flow that runs on the
    /// staged client is then protected from its own clean-up (senpi#6339): the tokens it would drop are the signed-in
    /// client's, so `Tokens` keeps them, and `Client` and `All` drop the staged client only - `All` its verifier and
    /// flow record too, when they are the caller's own. Whether the flow runs on the staged client is decided inside
    /// the update that writes, so no other flow's staging slips in between a read and the write.
    fn invalidate_credentials_in(
        store: &McpTokenStore,
        scope: CredentialScope,
        own_verifier: Option<&str>,
        staging: Option<Option<&str>>,
    ) -> Result<(), TokenStoreError> {
        if matches!(scope, CredentialScope::Discovery) {
            super::oauth::reset_discovery_cache();
            return Ok(());
        }
        store.with_lock(|locked| {
            let current = locked.read()?;
            let Some(mut next) = current else {
                // Nothing stored: an `All` clear still tidies the index/legacy record.
                if matches!(scope, CredentialScope::All) {
                    locked.clear_unlocked()?;
                }
                return Ok(());
            };
            let staged_flow = staging
                .is_some_and(|redirect| uses_staged_registration(&next, redirect))
                && matches!(
                    scope,
                    CredentialScope::All | CredentialScope::Client | CredentialScope::Tokens
                );
            if staged_flow {
                if !matches!(scope, CredentialScope::Tokens) {
                    next.pending_client_info = None;
                }
                if matches!(scope, CredentialScope::All)
                    && Self::owns_stored_flow(&next, own_verifier)
                {
                    next.code_verifier = None;
                    next.authorization_resource = None;
                    next.authorization_flow = None;
                }
                locked.write_unlocked(Some(&next))?;
                return Ok(());
            }
            match scope {
                // A single lock removes the record instead of marking it and clearing in
                // a second lock, so a concurrent staging cannot be wiped in between.
                CredentialScope::All => locked.clear_unlocked()?,
                CredentialScope::Tokens => {
                    next.access_token = None;
                    next.refresh_token = None;
                    next.expires_at = None;
                    next.obtained_at = None;
                    locked.write_unlocked(Some(&next))?;
                }
                CredentialScope::Client => {
                    next.client_info = None;
                    locked.write_unlocked(Some(&next))?;
                }
                CredentialScope::Verifier => {
                    if Self::owns_stored_flow(&next, own_verifier) {
                        next.code_verifier = None;
                        next.authorization_resource = None;
                        next.authorization_flow = None;
                    }
                    locked.write_unlocked(Some(&next))?;
                }
                CredentialScope::Discovery => (),
            }
            Ok(())
        })
    }
}
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error(transparent)]
    Store(#[from] TokenStoreError),
    #[error(transparent)]
    OAuth(Box<OAuthFlowError>),
}
