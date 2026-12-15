use super::oauth_errors::{OAuthFailureKind, OAuthFlowError, oauth_error_is_rejected_client};
use super::{
    oauth_provider::{CredentialScope, McpOAuthProvider, OAuthTokens, ProviderError},
    oauth_refresh::assert_s256_supported,
    token_store::McpAuthorizationFlow,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
/// Every request to the authorization server ends within this bound (senpi#7859).
pub const OAUTH_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
// Arc-wrapped payloads keep the error cloneable for the cross-caller refresh
// single-flight (oauth-refresh.ts shares one in-flight promise with every caller).
#[derive(Debug, Clone, thiserror::Error)]
pub enum OAuthRequestError {
    #[error(transparent)]
    Http(std::sync::Arc<reqwest::Error>),
    #[error(transparent)]
    Store(std::sync::Arc<super::token_store::TokenStoreError>),
    #[error(transparent)]
    Provider(std::sync::Arc<ProviderError>),
    #[error(transparent)]
    Flow(Box<OAuthFlowError>),
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Url(#[from] url::ParseError),
    #[error(transparent)]
    Json(std::sync::Arc<serde_json::Error>),
}
impl From<reqwest::Error> for OAuthRequestError {
    fn from(error: reqwest::Error) -> Self {
        Self::Http(std::sync::Arc::new(error))
    }
}
impl From<super::token_store::TokenStoreError> for OAuthRequestError {
    fn from(error: super::token_store::TokenStoreError) -> Self {
        Self::Store(std::sync::Arc::new(error))
    }
}
impl From<ProviderError> for OAuthRequestError {
    fn from(error: ProviderError) -> Self {
        Self::Provider(std::sync::Arc::new(error))
    }
}
impl From<serde_json::Error> for OAuthRequestError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(std::sync::Arc::new(error))
    }
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthServerInfo {
    pub authorization_server_url: String,
    pub authorization_server_metadata: Value,
    pub resource_metadata: Value,
}
type InfoFuture = futures::future::Shared<
    futures::future::BoxFuture<'static, Result<OAuthServerInfo, OAuthRequestError>>,
>;
static DISCOVERY_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, OAuthServerInfo>>,
> = std::sync::LazyLock::new(Default::default);
static DISCOVERY_INFLIGHT: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, (u64, InfoFuture)>>,
> = std::sync::LazyLock::new(Default::default);
static NEXT_FLIGHT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
fn locked<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
/// RFC 8707 resource value: query and fragment dropped, one trailing `/` removed.
pub fn normalize_resource_url(server_url: &str) -> String {
    let Ok(mut url) = url::Url::parse(server_url) else {
        return server_url.to_owned();
    };
    url.set_query(None);
    url.set_fragment(None);
    let mut text = url.to_string();
    if text.ends_with('/') {
        text.pop();
    }
    text
}
/// Cache/inflight key for a discovery result. A configured
/// `oauth.authServerMetadataUrl` document never shares a key with the ordinary
/// discovery path (or with a different metadata URL), so a configured document
/// cannot be served from, or leaked into, the generic discovery entry.
pub fn discovery_cache_key(server_url: &str, metadata_url: Option<&str>) -> String {
    let base = normalize_resource_url(server_url);
    match metadata_url {
        Some(metadata_url) => format!("{base}\u{001f}configured:{metadata_url}"),
        None => base,
    }
}
/// The RFC 8707 resource indicator for one MCP server, sent byte for byte on every authorization, code
/// exchange, refresh and client-credentials request. `Some` when the protected resource metadata names one;
/// metadata naming another origin, or a path that is not a prefix of the server's, is refused (RFC 9728
/// section 3.3): a token for that audience would be sent to this server. `checkResourceAllowed` upstream:
/// same origin, and the metadata's path a prefix of the server's.
pub fn select_mcp_resource(
    server_url: &str,
    resource_metadata: &Value,
    server_name: &str,
) -> Result<Option<String>, OAuthRequestError> {
    let Some(named) = resource_metadata
        .get("resource")
        .and_then(Value::as_str)
        .filter(|named| !named.is_empty())
    else {
        return Ok(None);
    };
    if !resource_names_this_server(server_url, named) {
        return Err(OAuthRequestError::Flow(Box::new(OAuthFlowError::new(
            OAuthFailureKind::ResourceMismatch,
            format!(
                "MCP server {server_name} ({server_url}) publishes protected resource metadata for {named}; refusing to request a token for another resource."
            ),
        ))));
    }
    Ok(Some(named.to_owned()))
}
/// `checkResourceAllowed` of the MCP SDK (`@modelcontextprotocol/sdk/shared/auth-utils.ts`): same origin, and the
/// server's path must start with the metadata's path (a trailing `/` is added to both, so `/mcp` covers `/mcp/sub`
/// but never `/mcpx`, and a metadata resource that names a deeper path than the server is refused). The check is
/// one-directional there, and it is one-directional here.
fn resource_names_this_server(server_url: &str, named: &str) -> bool {
    let (Ok(server), Ok(resource)) = (url::Url::parse(server_url), url::Url::parse(named)) else {
        return false;
    };
    if server.origin() != resource.origin() {
        return false;
    }
    let with_slash = |path: &str| {
        if path.ends_with('/') {
            path.to_owned()
        } else {
            format!("{path}/")
        }
    };
    let (server_path, resource_path) = (with_slash(server.path()), with_slash(resource.path()));
    if server_path.len() < resource_path.len() {
        return false;
    }
    server_path.starts_with(&resource_path)
}
/// The resource a token request carries (senpi#7875 D-04): the protected resource metadata's string verbatim when it
/// names this server (a server comparing byte for byte accepts only that), else the stored value, else
/// `normalize_resource_url` of the server URL. The grant records the value its request carried, whether or not the
/// metadata named it (upstream `saveTokens`: `flow.resource ?? discovery.resourceMetadata?.resource ??
/// serverResource`).
pub fn request_resource(
    server_url: &str,
    info: &OAuthServerInfo,
    stored: Option<&str>,
    server_name: &str,
) -> Result<String, OAuthRequestError> {
    if let Some(named) = select_mcp_resource(server_url, &info.resource_metadata, server_name)? {
        return Ok(named);
    }
    Ok(stored
        .map(str::to_owned)
        .unwrap_or_else(|| normalize_resource_url(server_url)))
}
/// The `resource_metadata` URL a server's 401/403 challenge named, per server URL (senpi#7875: signing in follows
/// the server's own challenge instead of guessing the well-known path). Process-wide, like the discovery cache.
static CHALLENGE_METADATA: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, String>>,
> = std::sync::LazyLock::new(Default::default);

/// Records the metadata URL a challenge named for `server_url`; an empty or absent value records nothing. The record
/// is keyed exactly like the discovery lookup (`normalize_resource_url`), and the URL is only kept when it passes
/// `trusted_metadata_url`: the challenge comes from the network, so a plaintext URL off loopback must not redirect
/// the sign-in (senpi#7875).
pub fn record_challenge_resource_metadata(server_url: &str, resource_metadata: Option<&str>) {
    let key = normalize_resource_url(server_url);
    let Some(resource_metadata) = resource_metadata
        .filter(|url| !url.is_empty())
        .filter(|url| trusted_metadata_url(url))
    else {
        // A challenge naming an untrusted URL must not leave an earlier one in place either.
        locked(&CHALLENGE_METADATA).remove(&key);
        return;
    };
    locked(&CHALLENGE_METADATA).insert(key, resource_metadata.to_owned());
}

/// Forgets the metadata URL a challenge named for `server_url`, so a URL that stopped answering is not handed to
/// every later sign-in (senpi#7875).
pub fn forget_challenge_resource_metadata(server_url: &str) {
    locked(&CHALLENGE_METADATA).remove(&normalize_resource_url(server_url));
}

/// The metadata URL the last challenge for `server_url` named, if any.
pub fn challenge_resource_metadata(server_url: &str) -> Option<String> {
    locked(&CHALLENGE_METADATA)
        .get(&normalize_resource_url(server_url))
        .cloned()
}

/// Records what a `WWW-Authenticate` answer on `server_url` names: the metadata URL the next sign-in starts from.
/// Used on every 401/403 the transport surfaces (senpi#7875).
pub fn record_challenge(server_url: &str, www_authenticate: Option<&str>) {
    let Some(challenge) = www_authenticate.and_then(super::challenge::parse_www_authenticate)
    else {
        return;
    };
    record_challenge_resource_metadata(server_url, challenge.resource_metadata.as_deref());
}

/// The `scope` an authorization request carries (MCP spec 2026-07-28 scope selection): an explicit `oauth.scopes`
/// always replaces the server's offer, and without one the protected resource metadata's `scopes_supported` is
/// requested instead of nothing (senpi#7875). `offline_access` is added on top only when the authorization server
/// lists it and a refresh token is wanted (senpi#7855 D-10, row 74). `None` sends no `scope` parameter.
pub fn authorization_scope(provider: &McpOAuthProvider, info: &OAuthServerInfo) -> Option<String> {
    // An explicit `oauth.scopes` (or a step-up's escalated set) is what the request carries; main's helper adds
    // `offline_access` to it when the authorization server offers that (senpi#7855 D-10, row 74).
    if let Some(scopes) = provider.effective_scopes() {
        return authorization_scope_for(&scopes, &info.authorization_server_metadata);
    }
    // Without one, the protected resource metadata's own `scopes_supported` is requested instead of nothing
    // (senpi#7875, row 92), again with `offline_access` on top where the server offers it.
    let resource_scopes = info
        .resource_metadata
        .get("scopes_supported")
        .and_then(Value::as_array)
        .map(|scopes| {
            scopes
                .iter()
                .filter_map(Value::as_str)
                .filter(|scope| !scope.is_empty())
                .map(str::to_owned)
                .collect::<Vec<String>>()
        });
    authorization_scope_for(
        resource_scopes.as_deref().unwrap_or(&[]),
        &info.authorization_server_metadata,
    )
}
/// Sets `resource` on a form: replaces the first occurrence in place, drops later duplicates, else appends.
pub fn add_resource_param(form: &mut Vec<(String, String)>, resource: &str) {
    let mut seen = false;
    form.retain_mut(|(key, value)| {
        if key != "resource" {
            return true;
        }
        if seen {
            return false;
        }
        seen = true;
        *value = resource.to_owned();
        true
    });
    if !seen {
        form.push(("resource".into(), resource.into()));
    }
}
/// Clears the process-wide discovery cache and the in-flight table.
pub fn reset_discovery_cache() {
    locked(&DISCOVERY_CACHE).clear();
    locked(&DISCOVERY_INFLIGHT).clear();
    locked(&CHALLENGE_METADATA).clear();
}
/// A metadata URL (named by a 401 challenge or by the configured `oauth.authServerMetadataUrl`) is trusted as
/// written, so it must not travel in the clear: https, or http on a loopback host (upstream `trustedMetadataUrl`).
fn trusted_metadata_url(value: &str) -> bool {
    url::Url::parse(value).is_ok_and(|url| {
        url.scheme() == "https"
            || (url.scheme() == "http"
                && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")))
    })
}
/// The authorization server metadata document `oauth.authServerMetadataUrl` names, used instead of discovery
/// (senpi#7855 D-13): its `issuer` becomes the grant's issuer, and the server URL names the protected resource so
/// no protected-resource lookup runs later.
async fn configured_authorization_server(
    server_url: &str,
    metadata_url: &str,
    client: &reqwest::Client,
    require_https: bool,
) -> Result<OAuthServerInfo, OAuthRequestError> {
    if !trusted_metadata_url(metadata_url) {
        return Err(OAuthRequestError::Flow(Box::new(OAuthFlowError::new(
            OAuthFailureKind::NeedsAuth,
            format!(
                "oauth.authServerMetadataUrl must be https, or http on a loopback host: {metadata_url}"
            ),
        ))));
    }
    let unreachable = |reason: String| {
        OAuthRequestError::Flow(Box::new(OAuthFlowError::new(
            OAuthFailureKind::Transient,
            format!(
                "Authorization server metadata at {metadata_url} could not be read ({reason})."
            ),
        )))
    };
    let response = client
        .get(metadata_url)
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|error| unreachable(error.to_string()))?;
    let status = response.status();
    if status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
    {
        return Err(unreachable(format!("HTTP {}", status.as_u16())));
    }
    let invalid = || {
        OAuthRequestError::Flow(Box::new(OAuthFlowError::new(
            OAuthFailureKind::NeedsAuth,
            format!(
                "oauth.authServerMetadataUrl {metadata_url} is not a valid authorization server metadata document with an https (or loopback) issuer."
            ),
        )))
    };
    if !response.status().is_success() {
        return Err(invalid());
    }
    let document = response.json::<Value>().await.map_err(|_| invalid())?;
    let issuer = document
        .get("issuer")
        .and_then(Value::as_str)
        .filter(|issuer| trusted_metadata_url(issuer))
        .ok_or_else(invalid)?
        .to_owned();
    for field in ["authorization_endpoint", "token_endpoint"] {
        if document
            .get(field)
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(invalid());
        }
    }
    if require_https {
        validate_info_https(
            server_url,
            &OAuthServerInfo {
                authorization_server_url: issuer.clone(),
                authorization_server_metadata: document.clone(),
                resource_metadata: Value::Null,
            },
        )?;
    }
    Ok(OAuthServerInfo {
        authorization_server_url: issuer.clone(),
        authorization_server_metadata: document,
        resource_metadata: json!({"resource": server_resource_url(server_url), "authorization_servers": [issuer]}),
    })
}
/// The server URL without its fragment (RFC 8707 section 2). `url::Url` normalises the text (a trailing slash on
/// an empty path, percent-encoding and case), so this is the parsed form, not the bytes as configured.
fn server_resource_url(server_url: &str) -> String {
    match url::Url::parse(server_url) {
        Ok(mut url) => {
            url.set_fragment(None);
            url.to_string()
        }
        Err(_) => server_url.to_owned(),
    }
}
fn check_https(url: &str, label: &str) -> Result<(), OAuthRequestError> {
    match url::Url::parse(url) {
        Ok(parsed) if parsed.scheme() == "https" => Ok(()),
        _ => Err(OAuthRequestError::Invalid(format!(
            "{label} must use https"
        ))),
    }
}
/// Enforces the https rule on the server URL, issuer and every endpoint of discovered metadata.
pub fn validate_info_https(
    server_url: &str,
    info: &OAuthServerInfo,
) -> Result<(), OAuthRequestError> {
    check_https(server_url, "Resource server URL")?;
    check_https(&info.authorization_server_url, "Authorization server URL")?;
    for field in [
        "authorization_endpoint",
        "token_endpoint",
        "registration_endpoint",
    ] {
        if let Some(endpoint) = info
            .authorization_server_metadata
            .get(field)
            .and_then(Value::as_str)
        {
            check_https(endpoint, field)?;
        }
    }
    Ok(())
}
pub async fn discover(
    provider: &McpOAuthProvider,
    client: &reqwest::Client,
) -> Result<OAuthServerInfo, OAuthRequestError> {
    let server_url = provider.store.server_url.clone();
    // `oauth.authServerMetadataUrl` replaces both discovery lookups (senpi#7855 D-13). Its document is cached under
    // a key that carries the metadata URL, never under the ordinary discovery key, so a configured document cannot
    // be served from, or leaked into, the generic discovery entry.
    if let Some(metadata_url) = provider.auth_server_metadata_url.clone() {
        let key = discovery_cache_key(&server_url, Some(&metadata_url));
        if let Some(info) = locked(&DISCOVERY_CACHE).get(&key).cloned() {
            if provider.require_https {
                validate_info_https(&server_url, &info)?;
            }
            return Ok(info);
        }
        let shared = {
            let mut inflight = locked(&DISCOVERY_INFLIGHT);
            match inflight.get(&key) {
                Some((_, existing)) => existing.clone(),
                None => {
                    let id = NEXT_FLIGHT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let (fetch_url, http, flight_key, require_https) = (
                        server_url.clone(),
                        client.clone(),
                        key.clone(),
                        provider.require_https,
                    );
                    let shared: InfoFuture =
                        futures::FutureExt::shared(futures::FutureExt::boxed(async move {
                            let result = configured_authorization_server(
                                &fetch_url,
                                &metadata_url,
                                &http,
                                require_https,
                            )
                            .await;
                            if let Ok(info) = &result {
                                locked(&DISCOVERY_CACHE).insert(flight_key.clone(), info.clone());
                            }
                            let mut inflight = locked(&DISCOVERY_INFLIGHT);
                            if inflight
                                .get(&flight_key)
                                .is_some_and(|(current, _)| *current == id)
                            {
                                inflight.remove(&flight_key);
                            }
                            result
                        }));
                    inflight.insert(key, (id, shared.clone()));
                    shared
                }
            }
        };
        let info = shared.await?;
        if provider.require_https {
            validate_info_https(&server_url, &info)?;
        }
        return Ok(info);
    }
    let key = discovery_cache_key(&server_url, None);
    let cached = locked(&DISCOVERY_CACHE).get(&key).cloned();
    if let Some(info) = cached {
        if provider.require_https {
            validate_info_https(&server_url, &info)?;
        }
        return Ok(info);
    }
    let shared = {
        let mut inflight = locked(&DISCOVERY_INFLIGHT);
        match inflight.get(&key) {
            Some((_, existing)) => existing.clone(),
            None => {
                let id = NEXT_FLIGHT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let (fetch_url, require, http, flight_key) = (
                    server_url.clone(),
                    provider.require_https,
                    client.clone(),
                    key.clone(),
                );
                let shared: InfoFuture =
                    futures::FutureExt::shared(futures::FutureExt::boxed(async move {
                        let result = discover_fetch(fetch_url, require, http).await;
                        if let Ok(info) = &result {
                            locked(&DISCOVERY_CACHE).insert(flight_key.clone(), info.clone());
                        }
                        let mut inflight = locked(&DISCOVERY_INFLIGHT);
                        if inflight
                            .get(&flight_key)
                            .is_some_and(|(current, _)| *current == id)
                        {
                            inflight.remove(&flight_key);
                        }
                        result
                    }));
                inflight.insert(key, (id, shared.clone()));
                shared
            }
        }
    };
    let info = shared.await?;
    if provider.require_https {
        validate_info_https(&server_url, &info)?;
    }
    Ok(info)
}
async fn get_metadata(
    client: &reqwest::Client,
    url: url::Url,
) -> Result<reqwest::Response, OAuthRequestError> {
    Ok(client
        .get(url)
        .timeout(OAUTH_REQUEST_TIMEOUT)
        .header("accept", "application/json")
        .header("mcp-protocol-version", "2025-11-25")
        .send()
        .await?)
}
async fn read_metadata(
    response: reqwest::Response,
    what: &str,
) -> Result<Value, OAuthRequestError> {
    let text = response.text().await?;
    serde_json::from_str::<Value>(&text)
        .ok()
        .filter(|value| !value.is_null())
        .ok_or_else(|| OAuthRequestError::Invalid(format!("{what} is not valid JSON")))
}
async fn discover_fetch(
    server_url: String,
    require_https: bool,
    client: reqwest::Client,
) -> Result<OAuthServerInfo, OAuthRequestError> {
    let resource = url::Url::parse(&server_url)?;
    if require_https {
        check_https(&server_url, "Resource server URL")?;
    }
    let mut metadata_url = resource.clone();
    metadata_url.set_path("/.well-known/oauth-protected-resource");
    metadata_url.set_query(None);
    metadata_url.set_fragment(None);
    // The URL the server's own challenge named comes first: it is where this deployment publishes its metadata.
    // A URL that does not answer — an error status, or a transport failure such as a refused connection — falls
    // back to the well-known one and is forgotten, so one unreachable answer cannot break every later sign-in for
    // the life of the process (senpi#7875).
    let challenged =
        challenge_resource_metadata(&server_url).and_then(|url| url::Url::parse(&url).ok());
    let response = match &challenged {
        Some(url) => match get_metadata(&client, url.clone()).await {
            Ok(response) if response.status().is_success() => response,
            _ => {
                forget_challenge_resource_metadata(&server_url);
                get_metadata(&client, metadata_url).await?
            }
        },
        None => get_metadata(&client, metadata_url).await?,
    };
    let status = response.status();
    let (issuer, resource_metadata) = if status.is_success() {
        let value = read_metadata(response, "Protected resource metadata").await?;
        let issuer = value
            .get("authorization_servers")
            .and_then(Value::as_array)
            .and_then(|servers| {
                servers
                    .iter()
                    .filter_map(Value::as_str)
                    .find(|server| !server.is_empty())
            })
            .map(str::to_owned)
            .ok_or_else(|| {
                OAuthRequestError::Invalid(
                    "Protected resource metadata lacks authorization_servers".into(),
                )
            })?;
        (issuer, value)
    } else if status.as_u16() == 404 {
        // Without protected resource metadata the server's origin root is the authorization server (MCP SDK
        // fallback); senpi#4194 validates its metadata issuer against the origin form.
        let mut origin = resource.clone();
        origin.set_path("/");
        origin.set_query(None);
        origin.set_fragment(None);
        (origin.to_string(), Value::Null)
    } else {
        return Err(OAuthRequestError::Invalid(format!(
            "Protected resource metadata request failed with status {}",
            status.as_u16()
        )));
    };
    let issuer_url = url::Url::parse(&issuer)?;
    if require_https {
        check_https(&issuer, "Authorization server URL")?;
    }
    let mut base = issuer_url.clone();
    base.set_query(None);
    base.set_fragment(None);
    let path = issuer_url.path().trim_end_matches('/').to_owned();
    let mut paths = vec![format!("/.well-known/oauth-authorization-server{path}")];
    if !path.is_empty() {
        paths.push("/.well-known/oauth-authorization-server".into());
    }
    let mut found = None;
    for (index, candidate) in paths.iter().enumerate() {
        let mut url = base.clone();
        url.set_path(candidate);
        let response = get_metadata(&client, url).await?;
        let status = response.status();
        if status.is_success() {
            found = Some(read_metadata(response, "Authorization server metadata").await?);
            break;
        }
        if status.as_u16() == 404 {
            if index + 1 < paths.len() {
                continue;
            }
            return Err(OAuthRequestError::Invalid(
                "Authorization server metadata not found".into(),
            ));
        }
        return Err(OAuthRequestError::Invalid(format!(
            "Authorization server metadata request failed with status {}",
            status.as_u16()
        )));
    }
    let mut authorization = found.ok_or_else(|| {
        OAuthRequestError::Invalid("Authorization server metadata not found".into())
    })?;
    for field in ["authorization_endpoint", "token_endpoint"] {
        if authorization
            .get(field)
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(OAuthRequestError::Invalid(format!(
                "Authorization server metadata is missing {field}"
            )));
        }
    }
    for field in [
        "authorization_endpoint",
        "token_endpoint",
        "registration_endpoint",
    ] {
        let Some(endpoint) = authorization
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        let parsed = url::Url::parse(&endpoint)?;
        if require_https && parsed.scheme() != "https" {
            return Err(OAuthRequestError::Invalid(format!(
                "{field} must use https"
            )));
        }
        authorization[field] = Value::String(parsed.to_string());
    }
    Ok(OAuthServerInfo {
        authorization_server_url: issuer,
        authorization_server_metadata: authorization,
        resource_metadata,
    })
}
/// Discovery whose metadata names the issuer it was fetched for (senpi#4194). A rejected document is evicted so a
/// server that fixes its metadata is rediscovered instead of staying cached.
pub async fn trusted_discover(
    provider: &McpOAuthProvider,
    client: &reqwest::Client,
) -> Result<(OAuthServerInfo, String), OAuthRequestError> {
    let info = discover(provider, client).await?;
    match super::oauth_issuer::validated_authorization_server_issuer(
        &info,
        &provider.store.server_name,
    ) {
        Ok(issuer) => Ok((info, issuer)),
        Err(error) => {
            locked(&DISCOVERY_CACHE).remove(&discovery_cache_key(
                &provider.store.server_url,
                provider.auth_server_metadata_url.as_deref(),
            ));
            Err(OAuthRequestError::Flow(error))
        }
    }
}
/// The discovery this process already trusts for the provider, without fetching (upstream `discoveryState()`):
/// absent when nothing was discovered, the metadata names another issuer, or stored credentials are stamped for
/// another authorization server.
pub async fn trusted_discovery_state(
    provider: &McpOAuthProvider,
) -> Result<Option<(OAuthServerInfo, String)>, OAuthRequestError> {
    let Some(info) = locked(&DISCOVERY_CACHE)
        .get(&discovery_cache_key(
            &provider.store.server_url,
            provider.auth_server_metadata_url.as_deref(),
        ))
        .cloned()
    else {
        return Ok(None);
    };
    let Ok(issuer) = super::oauth_issuer::validated_authorization_server_issuer(
        &info,
        &provider.store.server_name,
    ) else {
        return Ok(None);
    };
    // `read_async`: claiming a legacy grant waits on the migration lock, which must not block the
    // runtime this OAuth flow runs on.
    let stored = provider.store.read_async().await?;
    if !super::oauth_issuer::credentials_match_issuer(stored.as_ref(), &issuer) {
        return Ok(None);
    }
    Ok(Some((info, issuer)))
}
/// RFC 9207: an authorization response that names another authorization server, or that omits `iss` although this
/// server promises to send it, may have been injected by a mix-up attack; never exchange its code. The expected
/// issuer is the one this sign-in redirected to (senpi#7859), never whatever discovery names at answer time.
pub async fn assert_authorization_response_issuer(
    provider: &McpOAuthProvider,
    iss: Option<&str>,
) -> Result<McpAuthorizationFlow, OAuthRequestError> {
    // Owned, so nothing below is blocked by a borrow of the provider.
    let server = provider.store.server_name.clone();
    let refuse = |message: String| {
        OAuthRequestError::Flow(Box::new(OAuthFlowError::new(
            OAuthFailureKind::NeedsAuth,
            message,
        )))
    };
    let Some(flow) = provider.authorization_flow_async().await? else {
        return Err(refuse(format!(
            "MCP server {server} has no record of the sign-in this answer belongs to; restart with /mcp auth-start {server}."
        )));
    };
    match iss {
        None if !flow.iss_parameter_supported => Ok(flow),
        Some(iss) if iss == flow.issuer => Ok(flow),
        None => Err(refuse(format!(
            "MCP server {server} authorization response has no issuer although its authorization server promises one; restart with /mcp auth-start {server}."
        ))),
        Some(iss) => Err(refuse(format!(
            "MCP server {server} authorization response names another authorization server ({iss}); restart with /mcp auth-start {server}."
        ))),
    }
}
#[derive(Debug)]
pub struct BeginAuthResult {
    pub authorized: bool,
    pub authorization_url: Option<url::Url>,
}
pub async fn begin_authorization(
    provider: &mut McpOAuthProvider,
    client: &reqwest::Client,
) -> Result<BeginAuthResult, OAuthRequestError> {
    begin_authorization_inner(provider, client, false).await
}
/// Like `begin_authorization` but never short-circuits on stored tokens.
pub async fn begin_authorization_forced(
    provider: &mut McpOAuthProvider,
    client: &reqwest::Client,
) -> Result<BeginAuthResult, OAuthRequestError> {
    begin_authorization_inner(provider, client, true).await
}
async fn begin_authorization_inner(
    provider: &mut McpOAuthProvider,
    client: &reqwest::Client,
    force: bool,
) -> Result<BeginAuthResult, OAuthRequestError> {
    let (info, issuer) = trusted_discover(provider, client).await?;
    provider.bind_issuer_async(&issuer).await?;
    // RFC 9728 section 3.3 before anything is registered or authorized: metadata naming another service must
    // not produce a client registration or an authorization URL (senpi#7875 D-01).
    let resource = request_resource(
        &provider.store.server_url,
        &info,
        None,
        &provider.store.server_name,
    )?;
    assert_s256_supported(
        Some(&info.authorization_server_metadata),
        &provider.store.server_name,
    )
    .map_err(OAuthRequestError::Flow)?;
    if !force
        && provider
            .tokens_async(chrono::Utc::now().timestamp_millis() as f64)
            .await?
            .is_some()
    {
        return Ok(BeginAuthResult {
            authorized: true,
            authorization_url: None,
        });
    }
    let client_info = match provider
        .client_information_async(&info.authorization_server_metadata)
        .await?
    {
        Some(info) => info,
        None => {
            let endpoint = info
                .authorization_server_metadata
                .get("registration_endpoint")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    OAuthRequestError::Invalid(
                        "OAuth authorization server has no registration endpoint".into(),
                    )
                })?;
            let registered = client
                .post(endpoint)
                .timeout(OAUTH_REQUEST_TIMEOUT)
                .json(&provider.client_metadata())
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            provider
                .save_client_information_async(registered.clone(), Some(issuer.as_str()))
                .await?;
            registered
        }
    };
    let client_id = client_info
        .get("client_id")
        .and_then(Value::as_str)
        .ok_or_else(|| OAuthRequestError::Invalid("OAuth client has no client_id".into()))?;
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| OAuthRequestError::Invalid(error.to_string()))?;
    let verifier = URL_SAFE_NO_PAD.encode(bytes);
    // senpi#7859 & senpi#7875 D-04: the authorization server and the resource this flow redirects with are
    // recorded with its verifier before the redirect, so the answer is validated against that server and redeemed
    // with the exact same resource string, whatever discovery names by then.
    let flow = McpAuthorizationFlow {
        issuer: issuer.clone(),
        authorization_server_url: info.authorization_server_url.clone(),
        authorization_server_metadata: Some(info.authorization_server_metadata.clone()),
        iss_parameter_supported: info
            .authorization_server_metadata
            .get("authorization_response_iss_parameter_supported")
            == Some(&Value::Bool(true)),
        resource: resource.clone(),
        client_id: Some(client_id.to_owned()),
        redirect_uri: provider.redirect_url.clone(),
    };
    provider
        .save_code_verifier_flow(verifier.clone(), flow)
        .await?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = provider
        .state()
        .map_err(|error| OAuthRequestError::Invalid(error.to_string()))?;
    let endpoint = info
        .authorization_server_metadata
        .get("authorization_endpoint")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            OAuthRequestError::Invalid("OAuth metadata has no authorization endpoint".into())
        })?;
    let mut authorization = url::Url::parse(endpoint)?;
    {
        let mut query = authorization.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", client_id)
            .append_pair("code_challenge_method", "S256")
            .append_pair("code_challenge", &challenge)
            .append_pair("state", &state)
            .append_pair("resource", &resource);
        if let Some(redirect) = &provider.redirect_url {
            query.append_pair("redirect_uri", redirect);
        }
        if let Some(scope) = authorization_scope(provider, &info) {
            query.append_pair("scope", &scope);
        }
    }
    provider
        .redirect_to_authorization(authorization.clone())
        .await?;
    Ok(BeginAuthResult {
        authorized: false,
        authorization_url: Some(authorization),
    })
}
pub async fn complete_authorization(
    provider: &mut McpOAuthProvider,
    redirect: &str,
    client: &reqwest::Client,
) -> Result<(), OAuthRequestError> {
    let (code, iss) = parse_redirect(provider, redirect).await?;
    finish_authorization(provider, &code, iss.as_deref(), client).await
}
/// The paste flow's answer (senpi#7859): an answer with a missing or unknown state is discarded and the pending state
/// stays valid for the right answer; the issuer is then checked before any server-supplied `error` is believed, and a
/// refusal shows the server's own reason.
async fn parse_redirect(
    provider: &mut McpOAuthProvider,
    redirect: &str,
) -> Result<(String, Option<String>), OAuthRequestError> {
    // Owned, so the mutable `consume_state` below is not blocked by a borrow of the provider.
    let server = provider.store.server_name.clone();
    let flow = |message: String| {
        OAuthRequestError::Flow(Box::new(OAuthFlowError::new(
            OAuthFailureKind::NeedsAuth,
            message,
        )))
    };
    let url = url::Url::parse(redirect.trim()).map_err(|_| {
        flow(format!(
            "MCP server {server} received a malformed redirect URL; paste the full http://127.0.0.1/... address from your browser."
        ))
    })?;
    let param = |name: &str| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.to_string())
    };
    if !provider.consume_state(param("state").as_deref()) {
        return Err(OAuthRequestError::Flow(Box::new(OAuthFlowError::new(
            OAuthFailureKind::StateMismatch,
            format!(
                "MCP server {server} authorization state did not match (possible CSRF or a stale/replayed link); paste the redirect of the current sign-in, or restart with /mcp auth-start {server}."
            ),
        ))));
    }
    let iss = param("iss");
    assert_authorization_response_issuer(provider, iss.as_deref()).await?;
    if let Some(error) = param("error") {
        return Err(authorization_denied(
            &server,
            &error,
            param("error_description").as_deref(),
        ));
    }
    let code = param("code").filter(|value| !value.is_empty()).ok_or_else(|| {
        flow(format!(
            "MCP server {server} redirect URL has no authorization code; ensure you copied the entire address."
        ))
    })?;
    Ok((code, iss))
}

/// RFC 6749 section 4.1.2.1: the authorization server refused the sign-in; its error and description are shown.
pub fn authorization_denied(
    server: &str,
    error: &str,
    description: Option<&str>,
) -> OAuthRequestError {
    let code = super::oauth_errors::bounded_oauth_text(error);
    let detail = description
        .map(super::oauth_errors::bounded_oauth_text)
        .unwrap_or_default();
    let failure = OAuthFlowError::new(
        OAuthFailureKind::AuthorizationDenied,
        format!(
            "MCP server {server} sign-in was refused by its authorization server ({code}){}",
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        ),
    )
    .with_oauth_code(code.clone(), Some(detail.as_str()));
    OAuthRequestError::Flow(Box::new(failure))
}
pub async fn finish_authorization(
    provider: &McpOAuthProvider,
    code: &str,
    iss: Option<&str>,
    client: &reqwest::Client,
) -> Result<(), OAuthRequestError> {
    // senpi#7859: the code is redeemed at the authorization server this sign-in redirected to, with the client that
    // flow authorized with; another session's re-discovery never moves the redeem target.
    let flow = assert_authorization_response_issuer(provider, iss).await?;
    let server_name = &provider.store.server_name;
    let info = OAuthServerInfo {
        authorization_server_url: flow.authorization_server_url.clone(),
        // Without a recorded document the flow predates the record; discovery supplies it, held to the flow's issuer.
        authorization_server_metadata: flow
            .authorization_server_metadata
            .clone()
            .unwrap_or(Value::Null),
        resource_metadata: Value::Null,
    };
    let info = if info.authorization_server_metadata.is_null() {
        let (discovered, discovered_issuer) = trusted_discover(provider, client).await?;
        // RFC 9207: only the authorization server this sign-in redirected to may receive its code and verifier.
        if discovered_issuer != flow.issuer {
            return Err(OAuthRequestError::Flow(Box::new(OAuthFlowError::new(
                OAuthFailureKind::NeedsAuth,
                format!(
                    "MCP server {server_name} now discovers another authorization server ({discovered_issuer}) than the one this sign-in started with; restart with /mcp auth-start {server_name}."
                ),
            ))));
        }
        discovered
    } else {
        info
    };
    let issuer = flow.issuer.clone();
    // The client this flow authorized with, found by the id it recorded among the staged, configured and signed-in
    // registrations (a staged client is what an interactive sign-in registered for its own redirect URI,
    // senpi#6339). A record from before the flow stored its client falls back to what this provider would
    // authenticate with now.
    let (client_info, exchanged_staged) = match flow.client_id.as_deref() {
        Some(wanted) => {
            let record = provider.store.read_async().await?;
            let staged = record
                .as_ref()
                .and_then(|r| r.pending_client_info.as_ref())
                .map(|info| super::oauth_provider::names_client(info, wanted))
                .unwrap_or(false);
            let info = provider
                .client_named(&info.authorization_server_metadata, record.as_ref(), wanted)
                .map_err(OAuthRequestError::Flow)?;
            (info, staged)
        }
        None => {
            let info = provider
                .client_information_async(&info.authorization_server_metadata)
                .await?;
            (info, false)
        }
    };
    let client_info = client_info
    .ok_or_else(|| {
        OAuthRequestError::Flow(Box::new(OAuthFlowError::new(
            OAuthFailureKind::NeedsAuth,
            format!(
                "MCP server {server_name} has no client registration for this sign-in; restart with /mcp auth-start {server_name}."
            ),
        )))
    })?;
    let verifier = provider.code_verifier_async().await?;
    let mut form = vec![
        ("grant_type".into(), "authorization_code".into()),
        ("code".into(), code.into()),
        ("code_verifier".into(), verifier.clone()),
    ];
    // The exchange carries the resource the authorization request carried (senpi#7875 D-04 & senpi#7859):
    // the flow's recorded resource first, else any stored authorization_resource, else the normal selection,
    // so a metadata change between the two steps cannot turn an approved sign-in into `invalid_target`.
    let resource = if !flow.resource.is_empty() {
        flow.resource.clone()
    } else {
        let recorded = provider
            .store
            .read_async()
            .await?
            .and_then(|record| record.authorization_resource);
        match recorded {
            Some(resource) => resource,
            None => request_resource(
                &provider.store.server_url,
                &info,
                provider
                    .store
                    .read_async()
                    .await?
                    .and_then(|record| record.resource)
                    .as_deref(),
                &provider.store.server_name,
            )?,
        }
    };
    add_resource_param(&mut form, &resource);
    if let Some(redirect) = flow.redirect_uri.clone().or(provider.redirect_url.clone()) {
        form.push(("redirect_uri".into(), redirect));
    }
    match request_tokens(client, &info, &client_info, form).await {
        Ok(tokens) => {
            // The staged client replaces the signed-in one in the write that saves its tokens (senpi#6339), so the
            // refresh token this exchange issued is not dropped with the replaced grant.
            provider
                .save_exchanged_tokens_async(
                    &tokens,
                    chrono::Utc::now().timestamp_millis() as f64,
                    Some(issuer.as_str()),
                    client_info.clone(),
                    exchanged_staged,
                    Some(resource.as_str()),
                )
                .await?;
            // The answer is redeemed: its verifier and flow record are spent, but only
            // when the stored verifier is the one this exchange actually used.
            provider
                .invalidate_credentials_async_with_verifier(
                    CredentialScope::Verifier,
                    Some(verifier.as_str()),
                )
                .await?;
            Ok(())
        }
        Err(OAuthRequestError::Flow(error))
            if error.oauth_kind == OAuthFailureKind::InvalidGrant
                || super::oauth_errors::refused_authorization_code(&error) =>
        {
            // A refused code is spent; a refused client cannot sign in again. Stored tokens are another grant's.
            if oauth_error_is_rejected_client(&error) {
                let refused = client_info
                    .get("client_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                provider.drop_refused_client_async(refused).await?;
            }
            provider
                .invalidate_credentials_async_with_verifier(
                    CredentialScope::Verifier,
                    Some(verifier.as_str()),
                )
                .await?;
            let mut expired = OAuthFlowError::new(
                OAuthFailureKind::ExpiredCode,
                format!(
                    "MCP server {} authorization code was rejected or expired; restart with /mcp auth-start {}.",
                    provider.store.server_name, provider.store.server_name
                ),
            );
            // The server's own code and description stay readable on the reported failure (senpi#7859).
            if let Some(code) = error.oauth_error.clone() {
                expired = expired.with_oauth_code(code, error.oauth_error_description.as_deref());
            }
            Err(OAuthRequestError::Flow(Box::new(expired)))
        }
        Err(error) => Err(error),
    }
}
pub async fn request_tokens(
    client: &reqwest::Client,
    info: &OAuthServerInfo,
    client_info: &Value,
    form: Vec<(String, String)>,
) -> Result<OAuthTokens, OAuthRequestError> {
    request_tokens_with_timeout(client, info, client_info, form, OAUTH_REQUEST_TIMEOUT).await
}
/// `request_tokens` under a caller-chosen bound (senpi#7859): a test proves the bound with a server that never
/// answers, instead of reading the bound out of the source.
pub async fn request_tokens_with_timeout(
    client: &reqwest::Client,
    info: &OAuthServerInfo,
    client_info: &Value,
    mut form: Vec<(String, String)>,
    timeout: std::time::Duration,
) -> Result<OAuthTokens, OAuthRequestError> {
    let endpoint = info
        .authorization_server_metadata
        .get("token_endpoint")
        .and_then(Value::as_str)
        .ok_or_else(|| OAuthRequestError::Invalid("OAuth metadata has no token endpoint".into()))?;
    let id = client_info
        .get("client_id")
        .and_then(Value::as_str)
        .ok_or_else(|| OAuthRequestError::Invalid("OAuth client has no client_id".into()))?;
    let secret = client_info.get("client_secret").and_then(Value::as_str);
    let methods = info
        .authorization_server_metadata
        .get("token_endpoint_auth_methods_supported")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let supported = |method: &str| methods.iter().any(|value| value.as_str() == Some(method));
    let preferred = client_info
        .get("token_endpoint_auth_method")
        .and_then(Value::as_str)
        .filter(|method| {
            ["client_secret_basic", "client_secret_post", "none"].contains(method)
                && (methods.is_empty() || supported(method))
        });
    let method = preferred.unwrap_or_else(|| {
        if methods.is_empty() {
            if secret.is_some() {
                "client_secret_basic"
            } else {
                "none"
            }
        } else if secret.is_some() && supported("client_secret_basic") {
            "client_secret_basic"
        } else if secret.is_some() && supported("client_secret_post") {
            "client_secret_post"
        } else if supported("none") || secret.is_none() {
            "none"
        } else {
            "client_secret_post"
        }
    });
    let mut request = client
        .post(endpoint)
        .header("content-type", "application/x-www-form-urlencoded");
    match method {
        "client_secret_basic" => {
            let secret = secret.filter(|secret| !secret.is_empty()).ok_or_else(|| {
                OAuthRequestError::Invalid(
                    "client_secret_basic authentication requires a client_secret".into(),
                )
            })?;
            request = request.basic_auth(id, Some(secret));
        }
        "client_secret_post" => {
            form.push(("client_id".into(), id.into()));
            if let Some(secret) = secret.filter(|secret| !secret.is_empty()) {
                form.push(("client_secret".into(), secret.into()));
            }
        }
        _ => form.push(("client_id".into(), id.into())),
    }
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(&form)
        .finish();
    // senpi#7859: every authorization-server request ends within this bound (connecting through the body), so an
    // unresponsive server cannot hold the cross-process token lock.
    let response = request.timeout(timeout).body(body).send().await?;
    let status = response.status();
    let body = response.json::<Value>().await?;
    if !status.is_success() {
        // senpi#7859: the RFC 6749 section 5.2 `error` of the answer decides what a refusal drops; an answer that
        // carries none (a proxy error page, a status-only 5xx) is a transient failure, never a refusal.
        let code = body.get("error").and_then(Value::as_str);
        let description = body.get("error_description").and_then(Value::as_str);
        let kind = super::oauth_errors::classify_token_endpoint_failure(&body).into();
        // The message stays the bare code so nothing downstream has to parse text for it; the server's own
        // description travels beside it in `oauth_error_description`.
        let failure = match code {
            Some(code) => OAuthFlowError::new(kind, code).with_oauth_code(code, description),
            // No RFC 6749 code: a status-only answer is the server being unavailable, never a refusal.
            None => OAuthFlowError::new(
                OAuthFailureKind::Transient,
                format!("token endpoint answered {status}"),
            ),
        };
        return Err(OAuthRequestError::Flow(Box::new(failure)));
    }
    Ok(serde_json::from_value(body)?)
}
pub async fn client_credentials_grant(
    provider: &McpOAuthProvider,
    client: &reqwest::Client,
) -> Result<(), OAuthRequestError> {
    let (info, issuer) = trusted_discover(provider, client).await?;
    provider.bind_issuer_async(&issuer).await?;
    let information = provider
        .client_information_async(&info.authorization_server_metadata)
        .await?
        .ok_or_else(|| {
            OAuthRequestError::Flow(Box::new(OAuthFlowError::new(
                OAuthFailureKind::NeedsAuth,
                format!(
                    "MCP server {} client_credentials requires a clientId.",
                    provider.store.server_name
                ),
            )))
        })?;
    let mut form = vec![("grant_type".into(), "client_credentials".into())];
    // Upstream sends `scopeUnion(configured, step-up)`: only configured scopes, never the protected resource
    // metadata's `scopes_supported` (senpi#7875). `authorization_scope` would be wrong here since there is no
    // authorization request to steer.
    if let Some(scopes) = provider.effective_scopes() {
        form.push(("scope".into(), scopes.join(" ")));
    }
    let resource = request_resource(
        &provider.store.server_url,
        &info,
        None,
        &provider.store.server_name,
    )?;
    add_resource_param(&mut form, &resource);
    let tokens = request_tokens(client, &info, &information, form).await?;
    provider
        .save_tokens_with_issuer_async(
            &tokens,
            chrono::Utc::now().timestamp_millis() as f64,
            Some(issuer.as_str()),
            Some(resource.as_str()),
        )
        .await?;
    Ok(())
}
pub fn logout(provider: &McpOAuthProvider) -> Result<(), OAuthRequestError> {
    provider.store.clear()?;
    Ok(())
}
/// The `iss` of an authorization response, read without trusting anything else in the URL. The
/// caller checks it before any server-supplied error text is exposed (RFC 9207 mix-up defense).
pub fn authorization_response_issuer(
    input: &str,
    server: &str,
) -> Result<Option<String>, OAuthRequestError> {
    let flow = |message: String| {
        OAuthRequestError::Flow(Box::new(OAuthFlowError::new(
            OAuthFailureKind::NeedsAuth,
            message,
        )))
    };
    let url=url::Url::parse(input.trim()).map_err(|_|flow(format!("MCP server {server} received a malformed redirect URL; paste the full http://127.0.0.1/... address from your browser.")))?;
    Ok(url
        .query_pairs()
        .find(|(key, _)| key == "iss")
        .map(|(_, value)| value.to_string()))
}
pub fn is_rejected_authorization_code(message: &str) -> bool {
    let message = message.to_lowercase();
    message.contains("authorization code invalid")
        || (message.contains("authorization code") && message.contains("used"))
        || message.contains("pkce verification failed")
}

/// The `scope` query value for an interactive authorization request (senpi#7855, D-10): configured/effective
/// scopes plus `offline_access` only when the authorization server advertises it for a refresh-token grant.
fn authorization_scope_for(
    scopes: &[String],
    authorization_server_metadata: &Value,
) -> Option<String> {
    crate::auth::scope::select_authorization_scope(&crate::auth::scope::AuthorizationScopeInput {
        scopes_supported: Some(scopes),
        authorization_server_scopes: crate::auth::scope::scopes_supported(
            authorization_server_metadata,
        ),
        refresh_token_grant: true,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scopes(list: &[&str]) -> Vec<String> {
        list.iter().map(|scope| (*scope).to_owned()).collect()
    }

    /// senpi#7855 (row 74): the authorization request asks for `offline_access` only when the server offers it,
    /// so an OpenID Connect style server can issue refresh tokens; the chosen scope is what begin_authorization
    /// writes into the URL.
    #[test]
    fn the_authorization_scope_requests_offline_access_when_the_server_offers_it() {
        let offering = serde_json::json!({
            "scopes_supported": ["openid", "offline_access", "profile"]
        });
        assert_eq!(
            authorization_scope_for(&scopes(&["mcp"]), &offering).as_deref(),
            Some("mcp offline_access")
        );
        // Server does not offer offline_access: scope is sent unchanged.
        let no_offline = serde_json::json!({
            "scopes_supported": ["openid", "profile"]
        });
        assert_eq!(
            authorization_scope_for(&scopes(&["mcp"]), &no_offline).as_deref(),
            Some("mcp")
        );
        // No scope to send means no scope parameter at all (never send offline_access alone).
        assert_eq!(authorization_scope_for(&[], &offering), None);
    }

    /// The selected scope is written into the authorization URL's `scope` query parameter.
    #[test]
    fn the_authorization_url_carries_the_selected_scope() {
        let offering = serde_json::json!({
            "scopes_supported": ["openid", "offline_access"]
        });
        let scope = authorization_scope_for(&scopes(&["mcp"]), &offering).expect("scope");
        let mut url = url::Url::parse("https://auth.example.test/authorize").expect("url");
        url.query_pairs_mut().append_pair("scope", &scope);
        let pairs: Vec<(String, String)> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert!(
            pairs
                .iter()
                .any(|(k, v)| k == "scope" && v == "mcp offline_access"),
            "{pairs:?}"
        );
    }
}
