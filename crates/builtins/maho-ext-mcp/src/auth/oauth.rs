use super::oauth_errors::{
    OAuthFailureKind, OAuthFlowError, describe_oauth_error, oauth_error_code_is_invalid_grant,
    oauth_error_is_rejected_client, oauth_error_kind_for_code,
};
use super::{
    oauth_provider::{CredentialScope, McpOAuthProvider, OAuthTokens, ProviderError},
    oauth_refresh::assert_s256_supported,
    token_store::McpAuthorizationFlow,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::Value;
use sha2::{Digest, Sha256};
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
    let key = normalize_resource_url(&server_url);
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
    let response = get_metadata(&client, metadata_url).await?;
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
            locked(&DISCOVERY_CACHE).remove(&normalize_resource_url(&provider.store.server_url));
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
        .get(&normalize_resource_url(&provider.store.server_url))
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
    let Some(flow) = provider.authorization_flow() else {
        return Err(refuse(format!(
            "MCP server {server} has no record of the sign-in this answer belongs to; restart with /mcp auth-start {server}."
        )));
    };
    match iss {
        None if !flow.iss_parameter_supported => Ok(flow),
        Some(iss) if Some(iss) == Some(flow.issuer.as_str()) => Ok(flow),
        None => Err(refuse(format!(
            "MCP server {server} authorization response has no issuer although its authorization server promises one; restart with /mcp auth-start {server}."
        ))),
        Some(iss) => Err(refuse(format!(
            "MCP server {server} authorization response names another authorization server ({iss}); restart with /mcp auth-start {server}."
        ))),
    }
}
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
    // senpi#7859: the authorization server this flow redirects to is recorded with its verifier before the redirect,
    // so the answer is validated against it and its code redeemed there, whatever discovery names by then.
    let flow = McpAuthorizationFlow {
        issuer: issuer.clone(),
        authorization_server_url: info.authorization_server_url.clone(),
        authorization_server_metadata: Some(info.authorization_server_metadata.clone()),
        iss_parameter_supported: info
            .authorization_server_metadata
            .get("authorization_response_iss_parameter_supported")
            == Some(&Value::Bool(true)),
        resource: normalize_resource_url(&provider.store.server_url),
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
            .append_pair(
                "resource",
                &normalize_resource_url(&provider.store.server_url),
            );
        if let Some(redirect) = &provider.redirect_url {
            query.append_pair("redirect_uri", redirect);
        }
        if let Some(scopes) = provider.effective_scopes() {
            // senpi#7855 (D-10): an OpenID Connect style server issues a refresh token only with `offline_access`,
            // and only when it lists the scope itself.
            let scope = authorization_scope_for(&scopes, &info.authorization_server_metadata);
            if let Some(scope) = scope {
                query.append_pair("scope", &scope);
            }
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
        trusted_discover(provider, client).await?.0
    } else {
        info
    };
    let issuer = flow.issuer.clone();
    // The client this flow authorized with: the stored one, or the one it staged (a staged client is what an
    // interactive sign-in registered for its own redirect URI, senpi#6339).
    let stored = provider
        .client_information_async(&info.authorization_server_metadata)
        .await?;
    let staged = provider
        .store
        .read_async()
        .await?
        .and_then(|record| record.pending_client_info);
    let preferred = match (&stored, &staged) {
        (Some(_), Some(staged)) => Some(staged.clone()),
        (stored, _) => stored.clone(),
    };
    let client_info = preferred
        .filter(|info| {
            flow.client_id.as_deref().is_none_or(|client| {
                info.get("client_id").and_then(Value::as_str) == Some(client)
            })
        })
        .ok_or_else(|| {
            OAuthRequestError::Flow(Box::new(OAuthFlowError::new(
                OAuthFailureKind::NeedsAuth,
                format!(
                    "MCP server {server_name} has no client registration for this sign-in; restart with /mcp auth-start {server_name}."
                ),
            )))
        })?;
    let mut form = vec![
        ("grant_type".into(), "authorization_code".into()),
        ("code".into(), code.into()),
        (
            "code_verifier".into(),
            provider.code_verifier_async().await?,
        ),
    ];
    add_resource_param(&mut form, &flow.resource);
    if let Some(redirect) = flow.redirect_uri.clone().or(provider.redirect_url.clone()) {
        form.push(("redirect_uri".into(), redirect));
    }
    match request_tokens(client, &info, &client_info, form).await {
        Ok(tokens) => {
            provider
                .save_tokens_with_issuer_async(
                    &tokens,
                    chrono::Utc::now().timestamp_millis() as f64,
                    Some(issuer.as_str()),
                )
                .await?;
            // The answer is redeemed: its verifier and flow record are spent here, and a staged client was
            // promoted in the same write when its tokens were saved (senpi#6339). Re-promoting would not change
            // the record, and clearing the verifier again would only clear the spent flow.
            if !unstaged_client(&staged, &client_info) {
                provider.promote_staged_client().await?;
            }
            provider
                .invalidate_credentials_async(CredentialScope::Verifier)
                .await?;
            Ok(())
        }
        Err(error) => Err(exchange_refusal(provider, error)),
    }
}
/// What a refused authorization-code exchange leaves behind (senpi#7859): a refused code is spent, so its verifier
/// and flow record are dropped; a refused client cannot sign in again, so it is dropped too, unless it was this
/// flow's staged registration being dropped leaves the signed-in grant in place (senpi#6339 `dropStagedCredentials`).
/// Stored tokens of another grant are another flow's and survive either way.
/// Whether the client this flow exchanged with is its staged registration (senpi#6339 dropStagedCredentials): a staged
/// client's refusal drops only the staged record, while the signed-in grant survive. The promoted-in-the-same-write save handles the success case, and this function only names the
/// comparison once.
fn unstaged_client(staged: &Option<Value>, client_info: &Value) -> bool {
    staged.as_ref().is_some_and(|info| {
        info.get("client_id").and_then(Value::as_str)
            == client_info.get("client_id").and_then(Value::as_str)
    })
}

async fn exchange_refusal(
    provider: &McpOAuthProvider,
    error: OAuthRequestError,
) -> OAuthRequestError {
    let refused = |error: &OAuthRequestError| {
        matches!(
            error,
            OAuthRequestError::Flow(flow) if oauth_error_code_is_invalid_grant(flow)
        )
    };
    if !refused(&error) {
        return error;
    }
    let server = provider.store.server_name.clone();
    let client_refused = matches!(
        &error,
        OAuthRequestError::Flow(flow) if oauth_error_is_rejected_client(flow)
    );
    if client_refused {
        provider
            .invalidate_credentials_async(CredentialScope::Client)
            .await
            .ok();
    }
    provider
        .invalidate_credentials_async(CredentialScope::Verifier)
        .await
        .ok();
    OAuthRequestError::Flow(Box::new(OAuthFlowError::new(
        OAuthFailureKind::ExpiredCode,
        format!(
            "MCP server {} authorization server refused the authorization code ({}); restart with /mcp auth-start {}.",
            server,
            describe_oauth_error(match &error {
                OAuthRequestError::Flow(flow) => flow,
                _ => unreachable!("refused caller narrowed to a flow error"),
            }),
            server
        ),
    )))
}

/// The authorization server answered the token request with a non-success status (senpi#7859).
fn token_endpoint_error(_status: reqwest::StatusCode, body: &Value) -> OAuthRequestError {
    let code = body
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("token_error");
    let description = body
        .get("error_description")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty());
    let kind = oauth_error_kind_for_code(code);
    OAuthRequestError::Flow(Box::new(
        OAuthFlowError::new(kind, code).with_oauth_code(code, description),
    ))
}

/// The RFC 6749 section 5.2 `error` values that end a grant: the code (or grant) is dead, so a retry presents a
/// dead code again (senpi#7859). Every other error code is the authorization server's `Transient` answer.
pub async fn request_tokens(
    client: &reqwest::Client,
    info: &OAuthServerInfo,
    client_info: &Value,
    mut form: Vec<(String, String)>,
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
    let response = request.body(body).send().await?;
    let status = response.status();
    let body = response.json::<Value>().await?;
    if !status.is_success() {
        return Err(token_endpoint_error(status, &body));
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
    if let Some(scopes) = provider.effective_scopes() {
        form.push(("scope".into(), scopes.join(" ")));
    }
    add_resource_param(
        &mut form,
        &normalize_resource_url(&provider.store.server_url),
    );
    let tokens = request_tokens(client, &info, &information, form).await?;
    provider
        .save_tokens_with_issuer_async(
            &tokens,
            chrono::Utc::now().timestamp_millis() as f64,
            Some(issuer.as_str()),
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
