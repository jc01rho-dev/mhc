use super::{
    oauth::{OAuthRequestError, OAuthServerInfo, add_resource_param},
    oauth_provider::{
        McpOAuthProvider, OAuthTokens, merge_tokens_into_stored_auth, stored_auth_to_tokens,
    },
};
use super::{
    oauth_errors::{OAuthFailureKind, OAuthFlowError, TokenEndpointFailure},
    oauth_provider::{MAX_REFRESH_LEEWAY_MS, UNKNOWN_LIFETIME_LEEWAY_MS},
    token_store::McpStoredAuth,
};
use futures::FutureExt;
use serde_json::Value;
use std::sync::Arc;
type RefreshFuture = futures::future::Shared<
    futures::future::BoxFuture<'static, Result<OAuthTokens, OAuthRequestError>>,
>;
/// Whether this caller started the refresh or joined one another caller started (senpi#7859).
enum Join {
    Joined(RefreshFuture),
    Owned(RefreshFuture),
}
/// Injection seam for the refresh manager (upstream `RefreshManagerOptions`,
/// `mcp/auth/oauth-refresh.ts:15`). The pinned constructor takes `fetchFn`, `maxRetries`,
/// `retryDelayMs` and `discover`; this port keeps the transport client as the `fetchFn`
/// equivalent (it is passed in), and this struct carries the rest.
pub type DiscoverFn = Arc<
    dyn Fn(&str) -> futures::future::BoxFuture<'static, Result<OAuthServerInfo, OAuthRequestError>>
        + Send
        + Sync,
>;
#[derive(Clone, Default)]
pub struct RefreshManagerOptions {
    pub discover: Option<DiscoverFn>,
    pub max_retries: Option<usize>,
    pub retry_delay_ms: Option<u64>,
    /// The bound on one token request; `OAUTH_REQUEST_TIMEOUT` unless a test injects a shorter one (senpi#7859).
    pub request_timeout: Option<std::time::Duration>,
}
/// Why a refresh runs (upstream `RefreshRequest`): `rejected` is the fingerprint of the access token a server just
/// refused, so the refresh is skipped when another holder already replaced it (senpi#7859).
#[derive(Clone, Default)]
struct RefreshRequest {
    force: bool,
    rejected: Option<String>,
}
static REFRESHES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, (u64, RefreshFuture)>>,
> = std::sync::LazyLock::new(Default::default);
static NEXT_REFRESH_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
fn refreshes()
-> std::sync::MutexGuard<'static, std::collections::HashMap<String, (u64, RefreshFuture)>> {
    REFRESHES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
/// Whether a token refresh is currently running for this server URL (any manager in the process).
pub fn is_refresh_in_progress(server_url: &str) -> bool {
    refreshes().contains_key(server_url)
}
/// Number of token refreshes currently running in the process.
pub fn active_refresh_count() -> usize {
    refreshes().len()
}
pub struct McpRefreshManager {
    provider: Arc<McpOAuthProvider>,
    client: reqwest::Client,
    discover: Option<DiscoverFn>,
    pub max_retries: usize,
    pub retry_delay: std::time::Duration,
    /// The bound on one token request (senpi#7859).
    request_timeout: std::time::Duration,
}
impl McpRefreshManager {
    pub fn new(provider: Arc<McpOAuthProvider>, client: reqwest::Client) -> Self {
        Self::new_with_options(provider, client, RefreshManagerOptions::default())
    }
    pub fn new_with_options(
        provider: Arc<McpOAuthProvider>,
        client: reqwest::Client,
        options: RefreshManagerOptions,
    ) -> Self {
        Self {
            provider,
            client,
            discover: options.discover,
            max_retries: options.max_retries.unwrap_or(2),
            retry_delay: std::time::Duration::from_millis(options.retry_delay_ms.unwrap_or(50)),
            request_timeout: options
                .request_timeout
                .unwrap_or(super::oauth::OAUTH_REQUEST_TIMEOUT),
        }
    }
    pub async fn ensure_fresh(&self) -> Result<Option<OAuthTokens>, OAuthRequestError> {
        // tokens.json read + parse is blocking file I/O; keep it off the async workers.
        let provider = self.provider.clone();
        let record = tokio::task::spawn_blocking(move || provider.store.read())
            .await
            .map_err(|error| OAuthRequestError::Invalid(error.to_string()))??;
        let now = chrono::Utc::now().timestamp_millis() as f64;
        if record
            .as_ref()
            .and_then(|record| record.access_token.as_ref())
            .is_none()
        {
            return Ok(None);
        }
        if !is_token_stale(record.as_ref(), now) {
            return Ok(stored_auth_to_tokens(record.as_ref(), now));
        }
        self.refresh().await.map(Some)
    }
    pub fn provider(&self) -> &Arc<McpOAuthProvider> {
        &self.provider
    }
    pub async fn refresh(&self) -> Result<OAuthTokens, OAuthRequestError> {
        self.coalesced(RefreshRequest::default()).await
    }
    /// Refreshes after the server refused `rejected` (senpi#7859): the work runs under the same coalesced, locked path
    /// as the preemptive refresh, and is skipped when another holder of the sign-in already stored a newer token, so a
    /// rotating refresh token is never presented twice.
    pub async fn refresh_rejected(&self, rejected: &str) -> Result<OAuthTokens, OAuthRequestError> {
        self.coalesced(RefreshRequest {
            force: true,
            rejected: Some(crate::log::fingerprint_secret(rejected)),
        })
        .await
    }
    /// Refreshes even when the stored token still looks fresh (used after the server rejected it without naming it).
    pub async fn force_refresh(&self) -> Result<OAuthTokens, OAuthRequestError> {
        self.coalesced(RefreshRequest {
            force: true,
            rejected: None,
        })
        .await
    }
    async fn coalesced(&self, request: RefreshRequest) -> Result<OAuthTokens, OAuthRequestError> {
        match self.start_join(&request) {
            Join::Owned(shared) => shared.await,
            Join::Joined(shared) => {
                let result = shared.await;
                // senpi#7859: this refresh was started for another refusal, so its answer may be the very token
                // this caller was told is dead. Run one more, on this caller's own refusal, instead of handing it
                // back; the second pass must own its refresh, so it starts a new one when the first is still
                // settling.
                let stale = matches!(
                    (&result, request.rejected.as_deref()),
                    (Ok(tokens), Some(rejected))
                        if crate::log::fingerprint_secret(&tokens.access_token) == rejected
                );
                if !stale {
                    return result;
                }
                self.refresh_rejected_again(request.rejected.as_deref())
                    .await
            }
        }
    }
    /// One more refresh after a joined answer turned out to be the token the server had already refused
    /// (senpi#7859). It runs under the lock like every other refresh, so a holder that stored a fresh grant meanwhile
    /// still wins.
    async fn refresh_rejected_again(
        &self,
        rejected: Option<&str>,
    ) -> Result<OAuthTokens, OAuthRequestError> {
        self.refresh_locked(RefreshRequest {
            force: true,
            rejected: rejected.map(str::to_owned),
        })
        .await
    }
    /// Joins the refresh in flight for this server URL, or starts one (senpi#7859): one request per URL across every
    /// manager in the process. The work runs in a spawned task so it survives the first caller being dropped, and
    /// removes its own entry.
    fn start_join(&self, request: &RefreshRequest) -> Join {
        let key = self.provider.store.server_url.clone();
        let mut map = refreshes();
        if let Some((_, existing)) = map.get(&key) {
            return Join::Joined(existing.clone());
        }
        let id = NEXT_REFRESH_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let work = self.refresh_locked(request.clone());
        let owner = key.clone();
        let handle = tokio::spawn(async move {
            let result = work.await;
            let mut map = refreshes();
            if map.get(&owner).is_some_and(|(current, _)| *current == id) {
                map.remove(&owner);
            }
            result
        });
        let shared: RefreshFuture = async move {
            handle
                .await
                .unwrap_or_else(|error| Err(OAuthRequestError::Invalid(error.to_string())))
        }
        .boxed()
        .shared();
        map.insert(key, (id, shared.clone()));
        Join::Owned(shared)
    }
    fn refresh_locked(
        &self,
        request: RefreshRequest,
    ) -> futures::future::BoxFuture<'static, Result<OAuthTokens, OAuthRequestError>> {
        let provider = self.provider.clone();
        let client = self.client.clone();
        let max_retries = self.max_retries;
        let delay = self.retry_delay;
        let request_timeout = self.request_timeout;
        let discover = self.discover.clone();
        async move {
        let runtime=tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move ||provider.store.with_lock(|store| {
            let result=runtime.block_on(async {
                let current=store.read()?;let now=chrono::Utc::now().timestamp_millis() as f64;
                // Inside the lock: the reason to refresh is gone when another holder already replaced the refused token.
                let replaced=current.as_ref().and_then(|record|record.access_token.as_deref()).is_some_and(|token|match &request.rejected {Some(rejected)=>crate::log::fingerprint_secret(token)!=*rejected,None=>false});
                if replaced && let Some(tokens)=stored_auth_to_tokens(current.as_ref(),now){return Ok(tokens);}
                if !request.force && !is_token_stale(current.as_ref(),now) && let Some(tokens)=stored_auth_to_tokens(current.as_ref(),now){return Ok(tokens);}
                let refresh=current.as_ref().and_then(|record|record.refresh_token.clone()).ok_or_else(||OAuthRequestError::Flow(Box::new(OAuthFlowError::new(OAuthFailureKind::NeedsAuth,format!("MCP server {} has no refresh token",store.server_name)))))?;
                let info=match &discover {Some(discover)=>discover(&store.server_url).await?,None=>super::oauth::discover(&provider,&client).await?};
                // senpi#2940/#4194: a refresh token is presented only to the authorization server that issued it. A
                // grant bound elsewhere, or one that cannot be attributed at all, is a continuity break: drop it and
                // require a fresh sign-in rather than refreshing silently against whatever server discovery now names.
                let authorization_server=super::oauth_issuer::validated_authorization_server_issuer(&info,&store.server_name).map_err(OAuthRequestError::Flow)?;
                let issuer=current.as_ref().and_then(|record|record.issuer.clone());
                if issuer.is_none() || !super::oauth_issuer::credentials_match_issuer(current.as_ref(),&authorization_server) {
                    store.write_unlocked(None)?;
                    let message=match issuer {
                        None=>format!("MCP server {} has a saved sign-in with no record of the authorization server that issued it; credentials cleared, re-authentication required.",store.server_name),
                        Some(issuer)=>format!("MCP server {} now uses authorization server {authorization_server}, but its saved sign-in was issued by {issuer}; credentials cleared, re-authentication required.",store.server_name),
                    };
                    return Err(OAuthRequestError::Flow(Box::new(OAuthFlowError::new(OAuthFailureKind::NeedsAuth,message))));
                }
                let information=provider.client_information_for_metadata(Some(&info.authorization_server_metadata)).map_err(OAuthRequestError::Flow)?.ok_or_else(||OAuthRequestError::Flow(Box::new(OAuthFlowError::new(OAuthFailureKind::NeedsAuth,format!("MCP server {} is not registered",store.server_name)))))?;
                // senpi#7875 D-04: the metadata's resource verbatim when it names this server (a slash-spelled
                // stored value is rewritten below), else the stored one, else the normalized server URL.
                let resource=super::oauth::request_resource(&store.server_url,&info,current.as_ref().and_then(|record|record.resource.clone()).as_deref(),&store.server_name)?;
                let mut form=vec![("grant_type".into(),"refresh_token".into()),("refresh_token".into(),refresh.clone())];
                add_resource_param(&mut form,&resource);
                for attempt in 0..=max_retries {
                    match super::oauth::request_tokens_with_timeout(&client,&info,&information,form.clone(),request_timeout).await {
                        Ok(tokens)=>{let mut stored=merge_tokens_into_stored_auth(current.clone(),&tokens,&store.server_url,chrono::Utc::now().timestamp_millis() as f64,Some(authorization_server.as_str()));stored.resource=Some(resource.clone());store.write_unlocked(Some(&stored))?;return Ok(tokens);}
                        // senpi#7859: what a refusal drops follows the RFC 6749 section 5.2 code, and only a
                        // temporary failure is retried.
                        Err(error)=>{
                            let failure=classify_failure(&error);
                            if failure==TokenEndpointFailure::Transient {
                                if attempt<max_retries {tokio::time::sleep(delay).await;continue;}
                                return Err(OAuthRequestError::Flow(Box::new(OAuthFlowError::new(OAuthFailureKind::Transient,format!("MCP server {} token refresh failed transiently; will retry on next use.",store.server_name)))));
                            }
                            // A refresh that lost a race (senpi#7859): the store was read once for this request,
                            // so read it again and compare the refresh token the refusal actually describes.
                            let latest=store.read()?;
                            let superseded=failure==TokenEndpointFailure::GrantRejected&&latest.as_ref().and_then(|record|record.refresh_token.as_deref()).is_some_and(|token|token!=refresh);
                            if superseded && let Some(tokens)=stored_auth_to_tokens(latest.as_ref(),now){return Ok(tokens);}
                            store.write_unlocked(refused_record(failure,latest.as_ref()).as_ref())?;
                            return Err(refused_error(failure,&store.server_name,&error));
                        }
                    }
                }
                unreachable!("refresh loop always returns on its final attempt")
            });
            Ok(result)
        })).await.map_err(|error|OAuthRequestError::Invalid(error.to_string()))??
        }.boxed()
    }
}
pub fn refresh_leeway_ms(record: &McpStoredAuth) -> f64 {
    match (record.expires_at, record.obtained_at) {
        (Some(expires_at), Some(obtained_at)) => {
            MAX_REFRESH_LEEWAY_MS.min(0.1 * (expires_at - obtained_at))
        }
        _ => UNKNOWN_LIFETIME_LEEWAY_MS,
    }
}
pub fn is_token_stale(record: Option<&McpStoredAuth>, now: f64) -> bool {
    let Some(record) = record else {
        return true;
    };
    if record.access_token.as_ref().is_none_or(String::is_empty) {
        return true;
    }
    record
        .expires_at
        .is_some_and(|expires| expires - now <= refresh_leeway_ms(record))
}
pub fn assert_s256_supported(
    metadata: Option<&Value>,
    server: &str,
) -> Result<(), Box<OAuthFlowError>> {
    if metadata
        .and_then(|metadata| metadata.get("code_challenge_methods_supported"))
        .and_then(Value::as_array)
        .is_some_and(|methods| methods.contains(&Value::String("S256".into())))
    {
        return Ok(());
    }
    Err(Box::new(OAuthFlowError::new(
        OAuthFailureKind::S256Unsupported,
        format!(
            "MCP server {server} authorization server does not advertise PKCE S256 (code_challenge_methods_supported); refusing to authorize without proof-key protection."
        ),
    )))
}

/// The class of a failed token request (senpi#7859, RFC 6749 section 5.2). An OAuth error answer carries its code; a
/// network failure or an answer with no such code (a proxy error page, a status-only 5xx) is transient.
fn classify_failure(error: &OAuthRequestError) -> TokenEndpointFailure {
    use super::oauth_errors::classify_token_endpoint_failure;
    match error {
        // The token endpoint's own RFC 6749 section 5.2 answer: the code decides, never the message text.
        OAuthRequestError::Flow(flow) if flow.oauth_error.is_some() => {
            classify_token_endpoint_failure(&serde_json::json!({"error":flow.oauth_error}))
        }
        // A failure that names no RFC code is not a refusal: retry it instead of asking for a new sign-in.
        OAuthRequestError::Flow(_) => TokenEndpointFailure::Transient,
        OAuthRequestError::Http(http) if http.is_connect() => TokenEndpointFailure::Transient,
        other => classify_token_endpoint_failure(&Value::String(other.to_string())),
    }
}

/// What a refused refresh leaves in the store (senpi#7859): a spent grant loses its tokens and keeps the registration
/// it was issued for; a refused client loses both; any other refusal keeps the record as it was.
fn refused_record(
    failure: TokenEndpointFailure,
    current: Option<&McpStoredAuth>,
) -> Option<McpStoredAuth> {
    match failure {
        TokenEndpointFailure::GrantRejected => current.map(without_grant_tokens),
        TokenEndpointFailure::ClientRejected => current.map(|record| {
            let mut next = without_grant_tokens(record);
            next.client_info = None;
            next
        }),
        _ => current.cloned(),
    }
}

/// The record once its grant is spent: no tokens and no expiry; the client and discovery stay.
fn without_grant_tokens(record: &McpStoredAuth) -> McpStoredAuth {
    let mut next = record.clone();
    next.access_token = None;
    next.refresh_token = None;
    next.expires_at = None;
    next
}

/// The refusal the caller reports (senpi#7859): a spent grant reads as `invalid_grant`, every other refusal as
/// `needs_auth`, and the record it may discard was already written under the lock. The server's own RFC 6749 code
/// and description travel with the reported failure.
fn refused_error(
    failure: TokenEndpointFailure,
    server_name: &str,
    error: &OAuthRequestError,
) -> OAuthRequestError {
    let (message, code, description) = match error {
        OAuthRequestError::Flow(flow) => (
            super::oauth_errors::describe_oauth_error(flow),
            flow.oauth_error.clone(),
            flow.oauth_error_description.clone(),
        ),
        other => (other.to_string(), None, None),
    };
    let (kind, text) = match failure {
        TokenEndpointFailure::GrantRejected => (
            OAuthFailureKind::InvalidGrant,
            format!(
                "MCP server {server_name} refresh rejected ({message}); sign-in cleared, re-authentication required."
            ),
        ),
        TokenEndpointFailure::ClientRejected => (
            OAuthFailureKind::NeedsAuth,
            format!(
                "MCP server {server_name} refused its registered client ({message}); sign-in and client registration cleared, re-authentication required."
            ),
        ),
        _ => (
            OAuthFailureKind::NeedsAuth,
            format!(
                "MCP server {server_name} refresh refused ({message}); re-authentication required."
            ),
        ),
    };
    let reported = OAuthFlowError::new(kind, text);
    let reported = match code {
        Some(code) => reported.with_oauth_code(code, description.as_deref()),
        None => reported,
    };
    OAuthRequestError::Flow(Box::new(reported))
}
