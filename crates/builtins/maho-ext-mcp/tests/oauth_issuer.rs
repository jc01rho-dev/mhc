// Port of senpi test/mcp/4194-oauth-{metadata-issuer,client-issuer,root-fallback}.test.ts against a local fixture.
use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, Uri},
    response::{IntoResponse, Response},
};
use maho_ext_mcp::auth::{
    oauth::{
        OAuthRequestError, OAuthServerInfo, begin_authorization, begin_authorization_forced,
        client_credentials_grant, complete_authorization, reset_discovery_cache,
    },
    oauth_errors::OAuthFailureKind,
    oauth_issuer::{
        canonical_authorization_server_issuer, credentials_match_issuer,
        validated_authorization_server_issuer,
    },
    oauth_provider::McpOAuthProvider,
    oauth_refresh::McpRefreshManager,
    token_store::{McpStoredAuth, McpTokenStore},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Idp {
    issuer: String,
    metadata_issuer: String,
    prm: bool,
    reject_registration: bool,
    token_issuer: Option<String>,
    registrations: usize,
    token_refusal: Option<String>,
    requests: Vec<(String, String)>,
    /// RFC 6749 section 5.2 `error` the token endpoint answers a refresh with (senpi#7859).
    token_error: Option<&'static str>,
    /// Answer the token endpoint with a failure that names no RFC 6749 `error`: a proxy error page, not a refusal.
    token_failure_without_code: bool,
}
type Shared = Arc<Mutex<Idp>>;

async fn handle(State(idp): State<Shared>, uri: Uri, body: String) -> Response {
    let path = uri.path().to_owned();
    let mut idp = idp.lock().unwrap();
    if path.starts_with("/.well-known/oauth-protected-resource") {
        return if idp.prm {
            Json(json!({"authorization_servers":[idp.issuer]})).into_response()
        } else {
            StatusCode::NOT_FOUND.into_response()
        };
    }
    if path.starts_with("/.well-known/") {
        let issuer = idp.issuer.clone();
        return Json(json!({"issuer":idp.metadata_issuer,"authorization_endpoint":format!("{issuer}/authorize"),"token_endpoint":format!("{issuer}/token"),
            "registration_endpoint":format!("{issuer}/register"),"response_types_supported":["code"],"code_challenge_methods_supported":["S256"]}))
        .into_response();
    }
    idp.requests.push((path.clone(), body.clone()));
    if path.ends_with("/register") {
        idp.registrations += 1;
        if idp.reject_registration {
            return StatusCode::BAD_REQUEST.into_response();
        }
        return Json(
            json!({"client_id":format!("registered-{}",idp.registrations),"redirect_uris":[]}),
        )
        .into_response();
    }
    if path.ends_with("/token")
        && let Some(code) = idp.token_refusal.clone()
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": code, "error_description": "refused by the test server"})),
        )
            .into_response();
    }
    if path.ends_with("/token")
        && let Some(error) = idp.token_error
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":error,"error_description":"refused by the fixture"})),
        )
            .into_response();
    }
    if path.ends_with("/token") && idp.token_failure_without_code {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"message":"upstream authorization server unavailable"})),
        )
            .into_response();
    }
    let mut tokens =
        json!({"access_token":"new-access","refresh_token":"new-refresh","token_type":"Bearer"});
    if let Some(issuer) = idp.token_issuer.clone() {
        tokens["issuer"] = json!(issuer);
    }
    Json(tokens).into_response()
}

struct Fixture {
    idp: Shared,
    base: String,
    issuer: String,
    resource: String,
    root: tempfile::TempDir,
    client: reqwest::Client,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Fixture {
    fn store(&self) -> McpTokenStore {
        McpTokenStore::new(self.root.path(), "issuer", &self.resource)
    }
    fn provider(&self, client_id: Option<&str>) -> McpOAuthProvider {
        let mut provider = McpOAuthProvider::new(self.store());
        provider.require_https = false;
        provider.redirect_url = Some("http://127.0.0.1:8123/callback".into());
        provider.client_id = client_id.map(str::to_owned);
        provider
    }
    fn requests(&self) -> Vec<(String, String)> {
        self.idp.lock().unwrap().requests.clone()
    }
    fn set(&self, change: impl FnOnce(&mut Idp)) {
        change(&mut self.idp.lock().unwrap());
    }
}
async fn fixture() -> Fixture {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let issuer = format!("{base}/tenant");
    let idp: Shared = Arc::new(Mutex::new(Idp {
        issuer: issuer.clone(),
        metadata_issuer: issuer.clone(),
        prm: true,
        ..Default::default()
    }));
    let app = Router::new().fallback(handle).with_state(idp.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    // The process-wide discovery cache is keyed by resource; every fixture uses a fresh port.
    Fixture {
        idp,
        resource: format!("{base}/mcp"),
        base,
        issuer,
        root: tempfile::tempdir().unwrap(),
        client: reqwest::Client::new(),
        task,
    }
}
fn needs_auth<T>(result: Result<T, OAuthRequestError>) -> String {
    match result {
        Err(OAuthRequestError::Flow(error)) if error.oauth_kind == OAuthFailureKind::NeedsAuth => {
            error.to_string()
        }
        Err(other) => panic!("expected needs_auth, got {other:?}"),
        Ok(_) => panic!("expected needs_auth, got success"),
    }
}

#[test]
fn canonical_issuer_strips_only_an_origin_trailing_slash() {
    assert_eq!(
        canonical_authorization_server_issuer("https://a.example/"),
        "https://a.example"
    );
    assert_eq!(
        canonical_authorization_server_issuer("https://a.example/tenant/"),
        "https://a.example/tenant/"
    );
    assert_eq!(
        canonical_authorization_server_issuer("https://a.example/?q"),
        "https://a.example/?q"
    );
}

#[test]
fn metadata_issuer_is_compared_verbatim_and_only_the_root_fallback_is_normalized() {
    let info = |url: &str, issuer: &str, prm: bool| OAuthServerInfo {
        authorization_server_url: url.into(),
        authorization_server_metadata: json!({"issuer": issuer}),
        resource_metadata: if prm {
            json!({"authorization_servers":[url]})
        } else {
            Value::Null
        },
    };
    assert_eq!(
        validated_authorization_server_issuer(
            &info("https://r.example/", "https://r.example", false),
            "s"
        )
        .unwrap(),
        "https://r.example"
    );
    assert!(
        validated_authorization_server_issuer(
            &info("https://r.example/", "https://r.example", true),
            "s"
        )
        .is_err()
    );
    assert!(
        validated_authorization_server_issuer(
            &info("https://r.example", "https://r.example/", false),
            "s"
        )
        .is_err()
    );
    assert!(
        validated_authorization_server_issuer(
            &info(
                "https://a.example/tenant",
                "https://a.example/tenant/",
                true
            ),
            "s"
        )
        .is_err()
    );
    assert_eq!(
        validated_authorization_server_issuer(
            &info("https://a.example/tenant", "https://a.example/tenant", true),
            "s"
        )
        .unwrap(),
        "https://a.example/tenant"
    );
}

#[test]
fn every_credential_stamp_must_name_the_issuer() {
    let record = |grant: Option<&str>, client: Option<&str>| McpStoredAuth {
        issuer: grant.map(str::to_owned),
        client_info: Some(client.map_or_else(
            || json!({"client_id":"c"}),
            |issuer| json!({"client_id":"c","issuer":issuer}),
        )),
        ..Default::default()
    };
    assert!(credentials_match_issuer(None, "https://a"));
    assert!(credentials_match_issuer(
        Some(&record(None, None)),
        "https://a"
    ));
    assert!(credentials_match_issuer(
        Some(&record(Some("https://a/"), None)),
        "https://a"
    ));
    assert!(!credentials_match_issuer(
        Some(&record(Some("https://a"), Some("https://b"))),
        "https://a"
    ));
    assert!(!credentials_match_issuer(
        Some(&record(None, Some("https://a/tenant/"))),
        "https://a/tenant"
    ));
}

#[tokio::test]
async fn rejects_a_metadata_document_naming_another_issuer_before_any_request() {
    for wrong in ["https://other.example.com", "/tenant/"] {
        let fixture = fixture().await;
        let wrong = if wrong.starts_with('/') {
            format!("{}{wrong}", fixture.base)
        } else {
            wrong.to_owned()
        };
        fixture.set(|idp| idp.metadata_issuer = wrong);
        needs_auth(begin_authorization(&mut fixture.provider(None), &fixture.client).await);
        assert!(fixture.requests().is_empty());
    }
}

#[tokio::test]
async fn validates_rediscovered_metadata_before_a_refresh_sends_credentials() {
    let fixture = fixture().await;
    fixture
        .store()
        .write(McpStoredAuth {
            issuer: Some(fixture.issuer.clone()),
            access_token: Some("old-access".into()),
            refresh_token: Some("old-refresh".into()),
            expires_at: Some(0.0),
            ..Default::default()
        })
        .unwrap();
    fixture.set(|idp| idp.metadata_issuer = "https://other.example.com".into());
    let manager = McpRefreshManager::new(
        Arc::new(fixture.provider(Some("configured"))),
        fixture.client.clone(),
    );
    needs_auth(manager.refresh().await);
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn discovers_a_path_resource_without_prm_using_the_root_metadata_origin() {
    let fixture = fixture().await;
    fixture.set(|idp| {
        idp.prm = false;
        idp.issuer = fixture.base.clone();
        idp.metadata_issuer = fixture.base.clone();
    });
    assert!(
        !begin_authorization(&mut fixture.provider(None), &fixture.client)
            .await
            .unwrap()
            .authorized
    );
    fixture.set(|idp| idp.metadata_issuer = format!("{}/", fixture.base));
    reset_discovery_cache();
    needs_auth(begin_authorization(&mut fixture.provider(None), &fixture.client).await);
}

#[tokio::test]
async fn checks_a_pasted_error_response_issuer_before_exposing_its_error() {
    let fixture = fixture().await;
    let mut provider = fixture.provider(None);
    let begin = begin_authorization(&mut provider, &fixture.client)
        .await
        .unwrap();
    let state = begin
        .authorization_url
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1
        .into_owned();
    let mut input = url::Url::parse("http://127.0.0.1:8123/callback").unwrap();
    input
        .query_pairs_mut()
        .append_pair("state", &state)
        .append_pair("iss", "https://other.example.com")
        .append_pair("error", "untrusted-server-error");
    let message =
        needs_auth(complete_authorization(&mut provider, input.as_str(), &fixture.client).await);
    assert!(!message.contains("untrusted-server-error"), "{message}");
}

#[tokio::test]
async fn rejects_a_callback_when_its_credential_stamps_conflict() {
    let fixture = fixture().await;
    let mut provider = fixture.provider(None);
    let begin = begin_authorization(&mut provider, &fixture.client)
        .await
        .unwrap();
    let state = begin
        .authorization_url
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1
        .into_owned();
    fixture
        .store()
        .update(|current| {
            current.map(|mut record| {
                record.issuer = Some("https://other.example.com".into());
                record
            })
        })
        .unwrap();
    let before = fixture.requests().len();
    let redirect = format!(
        "http://127.0.0.1:8123/callback?code=code&state={state}&iss=https://other.example.com"
    );
    needs_auth(complete_authorization(&mut provider, &redirect, &fixture.client).await);
    assert_eq!(fixture.requests().len(), before);
}

#[tokio::test]
async fn never_sends_an_old_registration_to_a_changed_issuer() {
    let other = fixture().await;
    let other_issuer = other.issuer.clone();
    for changed in ["/other", other_issuer.as_str()] {
        let fixture = fixture().await;
        let changed = if changed.starts_with('/') {
            format!("{}{changed}", fixture.base)
        } else {
            changed.to_owned()
        };
        let issuer = fixture.issuer.clone();
        fixture
            .store()
            .write(McpStoredAuth {
                issuer: Some(issuer.clone()),
                access_token: Some("old-access".into()),
                refresh_token: Some("old-refresh".into()),
                client_info: Some(json!({"client_id":"old-client","client_secret":"old-secret","redirect_uris":[],"issuer":issuer})),
                ..Default::default()
            })
            .unwrap();
        fixture.set(|idp| {
            idp.issuer = changed.clone();
            idp.metadata_issuer = changed.clone();
        });
        needs_auth(client_credentials_grant(&fixture.provider(None), &fixture.client).await);
        assert!(fixture.requests().is_empty());
        assert!(fixture.store().read().unwrap().is_none());
    }
}

#[tokio::test]
async fn rejects_a_foreign_registration_even_when_the_refresh_token_issuer_matches() {
    let fixture = fixture().await;
    let issuer = fixture.issuer.clone();
    fixture
        .store()
        .write(McpStoredAuth {
            issuer: Some(issuer.clone()),
            access_token: Some("old-access".into()),
            refresh_token: Some("old-refresh".into()),
            expires_at: Some(0.0),
            client_info: Some(json!({"client_id":"foreign","client_secret":"old-secret","redirect_uris":[],"issuer":format!("{issuer}/")})),
            ..Default::default()
        })
        .unwrap();
    needs_auth(
        McpRefreshManager::new(Arc::new(fixture.provider(None)), fixture.client.clone())
            .refresh()
            .await,
    );
    assert!(fixture.requests().is_empty());
    assert!(fixture.store().read().unwrap().is_none());
}

#[tokio::test]
async fn stamps_tokens_and_registrations_and_reuses_the_registration_after_restart() {
    let fixture = fixture().await;
    let mut provider = fixture.provider(None);
    let begin = begin_authorization(&mut provider, &fixture.client)
        .await
        .unwrap();
    let state = begin
        .authorization_url
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1
        .into_owned();
    complete_authorization(
        &mut provider,
        &format!("http://127.0.0.1:8123/callback?code=code&state={state}"),
        &fixture.client,
    )
    .await
    .unwrap();
    let record = fixture.store().read().unwrap().unwrap();
    assert_eq!(record.issuer.as_deref(), Some(fixture.issuer.as_str()));
    let client_info = record.client_info.unwrap();
    assert_eq!(client_info["issuer"], fixture.issuer.as_str());
    assert_eq!(client_info["client_id"], "registered-1");
    let mut restarted = fixture.provider(None);
    begin_authorization(&mut restarted, &fixture.client)
        .await
        .unwrap();
    assert_eq!(fixture.idp.lock().unwrap().registrations, 1);
    let registration: Value = serde_json::from_str(&fixture.requests()[0].1).unwrap();
    assert_eq!(registration["application_type"], "native");
}

#[tokio::test]
async fn deletes_a_mismatched_registration_before_a_failed_re_registration() {
    let fixture = fixture().await;
    fixture
        .store()
        .write(McpStoredAuth {
            issuer: Some("https://old.example.com".into()),
            access_token: Some("old-access".into()),
            client_info: Some(json!({"issuer":"https://old.example.com","client_id":"old-client","redirect_uris":[]})),
            ..Default::default()
        })
        .unwrap();
    fixture.set(|idp| idp.reject_registration = true);
    assert!(
        begin_authorization(&mut fixture.provider(None), &fixture.client)
            .await
            .is_err()
    );
    let record = fixture.store().read().unwrap();
    assert!(
        record
            .as_ref()
            .is_none_or(|record| record.client_info.is_none() && record.access_token.is_none())
    );
    assert_eq!(
        fixture
            .requests()
            .iter()
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>(),
        ["/tenant/register"]
    );
}

#[test]
fn does_not_declare_a_redirect_application_type_without_redirects() {
    let root = tempfile::tempdir().unwrap();
    let mut provider = McpOAuthProvider::new(McpTokenStore::new(
        root.path(),
        "issuer",
        "https://r.example/mcp",
    ));
    assert!(provider.client_metadata().get("application_type").is_none());
    provider.redirect_url = Some("https://app.example/callback".into());
    assert_eq!(provider.client_metadata()["application_type"], "web");
}

// Port of senpi test/mcp/2940-oauth-issuer-binding.test.ts (GHSA-6qxp-vccf-f47h): stored credentials are bound to
// the authorization server that issued them. A refresh token is never posted to another authorization server, and a
// mismatch is a continuity break: the credentials are discarded and the user signs in again.
const OTHER_AS: &str = "https://other-authorization-server.invalid";

fn now_ms() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64
}
fn token_hits(fixture: &Fixture) -> usize {
    fixture
        .requests()
        .iter()
        .filter(|(path, _)| path.ends_with("/token"))
        .count()
}
fn refresh_requests(fixture: &Fixture) -> usize {
    fixture
        .requests()
        .iter()
        .filter(|(_, body)| body.contains("grant_type=refresh_token"))
        .count()
}
fn refresh_manager(fixture: &Fixture) -> McpRefreshManager {
    // A dynamic registration, so the refresh uses the stored registration the test asserts on.
    McpRefreshManager::new(Arc::new(fixture.provider(None)), fixture.client.clone())
}
async fn sign_in(fixture: &Fixture) {
    sign_in_as(fixture, Some("static-client")).await
}
/// A sign-in whose provider configures no client, so the fixture's registration endpoint registers one.
async fn sign_in_registered(fixture: &Fixture) {
    sign_in_as(fixture, None).await
}
async fn sign_in_as(fixture: &Fixture, client_id: Option<&str>) {
    let mut provider = fixture.provider(client_id);
    let begin = begin_authorization(&mut provider, &fixture.client)
        .await
        .unwrap();
    let state = begin
        .authorization_url
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1
        .into_owned();
    complete_authorization(
        &mut provider,
        &format!("http://127.0.0.1:8123/callback?code=code&state={state}"),
        &fixture.client,
    )
    .await
    .unwrap();
}
fn expire_soon(fixture: &Fixture, change: impl FnOnce(&mut McpStoredAuth)) {
    fixture
        .store()
        .update(|current| {
            let mut record = current.unwrap();
            mark_near_expiry(&mut record);
            change(&mut record);
            Some(record)
        })
        .unwrap();
}
/// A stored sign-in whose access token is about to expire: a one-hour token with 10 s left, inside the refresh
/// leeway (a tenth of the lifetime, at most a minute), so the next use refreshes it (senpi#7859 `nearExpiry`).
fn mark_near_expiry(record: &mut McpStoredAuth) {
    let now = now_ms();
    record.expires_at = Some(now + 10_000.0);
    record.obtained_at = Some(now - 3_590_000.0);
}
fn unattributed_grant(fixture: &Fixture) -> McpStoredAuth {
    let mut grant = McpStoredAuth {
        access_token: Some("AT_older".into()),
        refresh_token: Some("RT_older".into()),
        resource: Some(fixture.resource.clone()),
        ..Default::default()
    };
    mark_near_expiry(&mut grant);
    grant
}
fn terminal_needs_auth<T>(result: Result<T, OAuthRequestError>) {
    match result {
        Err(OAuthRequestError::Flow(error)) => {
            assert_eq!(error.oauth_kind, OAuthFailureKind::NeedsAuth);
            assert!(error.terminal);
        }
        Err(other) => panic!("expected needs_auth, got {other:?}"),
        Ok(_) => panic!("expected needs_auth, got success"),
    }
}

#[tokio::test]
async fn binding_a_sign_in_records_the_issuer_and_hands_the_refresh_token_out() {
    let fixture = fixture().await;
    sign_in(&fixture).await;
    let record = fixture.store().read().unwrap().unwrap();
    assert_eq!(record.issuer.as_deref(), Some(fixture.issuer.as_str()));
    let tokens = fixture.provider(None).tokens(now_ms()).unwrap().unwrap();
    assert_eq!(tokens.refresh_token.as_deref(), Some("new-refresh"));
}

#[tokio::test]
async fn binding_tokens_from_another_issuer_are_discarded_without_sending_the_refresh_token() {
    let fixture = fixture().await;
    sign_in(&fixture).await;
    expire_soon(&fixture, |record| record.issuer = Some(OTHER_AS.into()));
    let before = token_hits(&fixture);
    terminal_needs_auth(refresh_manager(&fixture).ensure_fresh().await);
    assert_eq!(token_hits(&fixture), before);
    assert!(fixture.store().read().unwrap().is_none());
}

#[tokio::test]
async fn binding_a_refresh_naming_another_issuer_keeps_the_grant_bound_to_the_issuing_server() {
    let fixture = fixture().await;
    sign_in(&fixture).await;
    expire_soon(&fixture, |_| {});
    fixture.idp.lock().unwrap().token_issuer = Some(OTHER_AS.into());
    let before = refresh_requests(&fixture);
    let refreshed = refresh_manager(&fixture).ensure_fresh().await.unwrap();
    assert_eq!(refresh_requests(&fixture), before + 1);
    let record = fixture.store().read().unwrap().unwrap();
    assert_eq!(record.issuer.as_deref(), Some(fixture.issuer.as_str()));
    let access = record
        .access_token
        .as_deref()
        .expect("refreshed access token");
    assert_eq!(refreshed.expect("fresh tokens").access_token, access);
}

#[tokio::test]
async fn binding_a_refresh_at_the_issuing_server_keeps_the_issuer_stamp() {
    let fixture = fixture().await;
    sign_in(&fixture).await;
    expire_soon(&fixture, |_| {});
    refresh_manager(&fixture).ensure_fresh().await.unwrap();
    let record = fixture.store().read().unwrap().unwrap();
    assert_eq!(record.issuer.as_deref(), Some(fixture.issuer.as_str()));
}

#[tokio::test]
async fn binding_a_legacy_discovery_record_attributes_the_grant_and_refreshes_there() {
    let fixture = fixture().await;
    sign_in(&fixture).await;
    let issuer = fixture.issuer.clone();
    expire_soon(&fixture, |record| {
        record.issuer = None;
        record.extra.insert(
            "discoveryState".into(),
            json!({"authorizationServerUrl": issuer}),
        );
    });
    let before = token_hits(&fixture);
    refresh_manager(&fixture).ensure_fresh().await.unwrap();
    assert_eq!(token_hits(&fixture), before + 1);
    let record = fixture.store().read().unwrap().unwrap();
    assert_eq!(record.issuer.as_deref(), Some(fixture.issuer.as_str()));
}

#[tokio::test]
async fn binding_an_unattributed_legacy_grant_sends_nothing_and_requires_sign_in() {
    let fixture = fixture().await;
    fixture.store().write(unattributed_grant(&fixture)).unwrap();
    let tokens = fixture.provider(None).tokens(now_ms()).unwrap().unwrap();
    assert!(tokens.refresh_token.is_none());
    terminal_needs_auth(refresh_manager(&fixture).ensure_fresh().await);
    assert_eq!(token_hits(&fixture), 0);
    assert!(fixture.store().read().unwrap().is_none());
}

#[tokio::test]
async fn binding_discovery_never_sends_an_unattributed_refresh_token() {
    for run in ["begin_authorization", "client_credentials_grant"] {
        let fixture = fixture().await;
        fixture.store().write(unattributed_grant(&fixture)).unwrap();
        let provider = fixture.provider(Some("static-client"));
        if run == "begin_authorization" {
            let mut provider = provider;
            begin_authorization(&mut provider, &fixture.client)
                .await
                .unwrap();
        } else {
            client_credentials_grant(&provider, &fixture.client)
                .await
                .unwrap();
        }
        assert_eq!((run, refresh_requests(&fixture)), (run, 0));
        // A client_credentials grant may legitimately mint a new refresh token; the old one is gone either way.
        let record = fixture.store().read().unwrap().unwrap();
        assert_ne!(
            record.refresh_token.as_deref(),
            Some("RT_older"),
            "{run} kept the unattributed refresh token"
        );
    }
}

// Upstream asserts the stamp survives the SDK's rediscovery because its persisted discovery record is reused; mhc
// has no persisted discovery, so the grant is attributed from the legacy record and dropped by the mismatch instead.
// Either way nothing is sent and the grant is never re-attributed to the server discovered now.
#[tokio::test]
async fn binding_a_grant_whose_sign_in_discovered_another_server_stays_bound_to_it() {
    let fixture = fixture().await;
    let mut grant = unattributed_grant(&fixture);
    grant.extra.insert(
        "discoveryState".into(),
        json!({"authorizationServerUrl": OTHER_AS}),
    );
    fixture.store().write(grant).unwrap();
    let record = fixture.store().read().unwrap().unwrap();
    assert_eq!(record.issuer.as_deref(), Some(OTHER_AS));

    begin_authorization(
        &mut fixture.provider(Some("static-client")),
        &fixture.client,
    )
    .await
    .unwrap();
    assert_eq!(refresh_requests(&fixture), 0);
    assert!(
        fixture
            .store()
            .read()
            .unwrap()
            .is_none_or(|record| record.refresh_token.is_none()
                && record.issuer.as_deref() != Some(fixture.issuer.as_str()))
    );
}

/// senpi#7859 (`oauth-flow-record.test.ts`): the sign-in records the authorization server it redirected to beside its
/// PKCE verifier, and the code is redeemed there with the client that flow authorized with — even when another
/// session's re-discovery names a different token endpoint by the time the answer arrives.
#[tokio::test]
async fn the_code_is_redeemed_at_the_authorization_server_the_sign_in_started_with() {
    let fixture = fixture().await;
    let mut provider = fixture.provider(Some("static-client"));
    let begin = begin_authorization(&mut provider, &fixture.client)
        .await
        .unwrap();
    let redirect = begin.authorization_url.unwrap();

    let flow = provider
        .authorization_flow()
        .expect("the sign-in records its authorization server");
    assert_eq!(flow.issuer, fixture.issuer);
    assert_eq!(flow.authorization_server_url, fixture.issuer);
    assert_eq!(
        flow.resource,
        maho_ext_mcp::auth::oauth::normalize_resource_url(&fixture.resource)
    );

    // Another session's re-discovery now advertises a different authorization server for the same resource.
    let other = format!("{}/other", fixture.base);
    fixture.set(|idp| idp.issuer = other.clone());
    reset_discovery_cache();

    let state = redirect
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1
        .into_owned();
    complete_authorization(
        &mut provider,
        &format!("http://127.0.0.1:8123/callback?code=code&state={state}"),
        &fixture.client,
    )
    .await
    .unwrap();

    // The fixture records each request's path, so the flow's own tenant path proves which server was asked: the
    // re-discovered `/other` would have shown up as `/other/token`.
    let issuer_path = url::Url::parse(&fixture.issuer)
        .unwrap()
        .path()
        .trim_end_matches('/')
        .to_owned();
    let token_paths: Vec<String> = fixture
        .requests()
        .into_iter()
        .filter(|(path, _)| path.ends_with("/token"))
        .map(|(path, _)| path)
        .collect();
    assert_eq!(token_paths, vec![format!("{issuer_path}/token")]);
    let record = fixture.store().read().unwrap().unwrap();
    assert_eq!(record.issuer.as_deref(), Some(fixture.issuer.as_str()));
    assert_eq!(record.access_token.as_deref(), Some("new-access"));
}

/// senpi#7859: an answer with no recorded sign-in, or one whose client is not the flow's, never redeems a code.
#[tokio::test]
async fn an_answer_without_its_flow_record_is_refused_before_the_token_endpoint() {
    let fixture = fixture().await;
    let provider = fixture.provider(Some("static-client"));
    let before = token_hits(&fixture);
    terminal_needs_auth(
        maho_ext_mcp::auth::oauth::finish_authorization(&provider, "code", None, &fixture.client)
            .await,
    );
    assert_eq!(token_hits(&fixture), before);
    assert!(
        fixture
            .store()
            .read()
            .unwrap()
            .is_none_or(|record| record.access_token.is_none())
    );
}

/// senpi#7859: the recorded flow outlives the process (it is stored with the verifier), and a spent verifier takes
/// its flow record with it.
#[tokio::test]
async fn the_flow_record_is_stored_with_the_verifier_and_cleared_with_it() {
    let fixture = fixture().await;
    let mut provider = fixture.provider(Some("static-client"));
    begin_authorization(&mut provider, &fixture.client)
        .await
        .unwrap();
    let record = fixture.store().read().unwrap().unwrap();
    assert!(record.code_verifier.is_some());
    let stored = record.authorization_flow.expect("persisted flow record");
    assert_eq!(stored.issuer, fixture.issuer);

    // A fresh provider (another process) reads the record back from the store.
    let reloaded = fixture.provider(Some("static-client"));
    assert_eq!(reloaded.authorization_flow(), Some(stored));

    maho_ext_mcp::auth::oauth_provider::McpOAuthProvider::invalidate_credentials(
        &reloaded,
        maho_ext_mcp::auth::oauth_provider::CredentialScope::Verifier,
    )
    .unwrap();
    let record = fixture.store().read().unwrap().unwrap();
    assert!(record.code_verifier.is_none());
    assert!(record.authorization_flow.is_none());
}

/// senpi#7827 (`7827-oauth-flow-verifier.test.ts`): the PKCE verifier belongs to the flow that sent the authorize
/// request. Another connect starting an authorization between authorize and exchange writes its own verifier; the
/// approving flow still redeems with its own.
#[tokio::test]
async fn a_second_flow_does_not_replace_the_verifier_the_approving_sign_in_redeems_with() {
    let fixture = fixture().await;
    let mut approving = fixture.provider(Some("static-client"));
    let begin = begin_authorization(&mut approving, &fixture.client)
        .await
        .unwrap();
    let state = begin
        .authorization_url
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1
        .into_owned();
    let own = approving.code_verifier().unwrap();

    // Another connect meets a token-less 401 and starts its own authorization against the same server record.
    let mut other = fixture.provider(Some("static-client"));
    begin_authorization(&mut other, &fixture.client)
        .await
        .unwrap();
    let other_verifier = other.code_verifier().unwrap();
    assert_eq!(
        fixture.store().read().unwrap().unwrap().code_verifier,
        Some(other_verifier.clone())
    );

    complete_authorization(
        &mut approving,
        &format!("http://127.0.0.1:8123/callback?code=code&state={state}"),
        &fixture.client,
    )
    .await
    .unwrap();

    let sent = fixture
        .requests()
        .into_iter()
        .find(|(path, body)| {
            path.ends_with("/token") && body.contains("grant_type=authorization_code")
        })
        .expect("the code exchange reached the token endpoint")
        .1;
    let verifier = url::form_urlencoded::parse(sent.as_bytes())
        .find(|(key, _)| key == "code_verifier")
        .map(|(_, value)| value.into_owned())
        .expect("the exchange carries a verifier");
    assert_eq!(verifier, own);
    assert_ne!(verifier, other_verifier);
}

/// senpi#7827: a spent flow's verifier is gone, so its answer is refused before the token endpoint.
#[tokio::test]
async fn a_spent_sign_in_cannot_redeem_its_code_again() {
    let fixture = fixture().await;
    let mut provider = fixture.provider(Some("static-client"));
    let begin = begin_authorization(&mut provider, &fixture.client)
        .await
        .unwrap();
    let state = begin
        .authorization_url
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1
        .into_owned();

    provider
        .invalidate_credentials(maho_ext_mcp::auth::oauth_provider::CredentialScope::Verifier)
        .unwrap();
    assert!(provider.code_verifier().is_err());
    let refused = complete_authorization(
        &mut provider,
        &format!("http://127.0.0.1:8123/callback?code=code&state={state}"),
        &fixture.client,
    )
    .await;
    assert!(refused.is_err(), "a spent sign-in cannot redeem a code");
    assert_eq!(token_hits(&fixture), 0);
}

/// senpi#6339 (`6327-oauth-registered-redirect.test.ts`): a sign-in that stages a new client for its own redirect URI
/// keeps the signed-in client and its refresh token while the exchange is pending, and a refused exchange leaves them
/// in place, so a background refresh still works.
#[tokio::test]
async fn a_failed_exchange_under_a_staged_client_keeps_the_signed_in_grant() {
    let fixture = fixture().await;
    sign_in_registered(&fixture).await;
    let signed_in = fixture.store().read().unwrap().unwrap();
    assert!(signed_in.client_info.is_some());

    // A sign-in command's provider registers a client of its own; that registration is staged, not promoted.
    let signed_in_client = signed_in
        .client_info
        .as_ref()
        .and_then(|info| info.get("client_id"))
        .and_then(serde_json::Value::as_str)
        .expect("the sign-in registered a client")
        .to_owned();
    let mut flow = fixture.provider(Some(&signed_in_client));
    flow.require_registered_redirect = true;
    // The flow re-saves the client the grant is already signed in with: that is no replacement, so nothing is staged
    // (upstream `withRegistration`: `replaced === undefined || replaced === registration.client_id`).
    flow.save_client_information(
        json!({ "client_id": signed_in_client }),
        Some(&fixture.issuer),
    )
    .unwrap();
    let record = fixture.store().read().unwrap().unwrap();
    assert_eq!(record.client_info, signed_in.client_info);
    assert!(
        record.pending_client_info.is_none(),
        "the same client is not a replacement"
    );

    let mut staged =
        json!({"client_id": "staged-client", "redirect_uris": ["http://127.0.0.1:8123/callback"]});
    staged["issuer"] = serde_json::Value::String(fixture.issuer.clone());
    flow.save_client_information(staged.clone(), Some(&fixture.issuer))
        .unwrap();
    let record = fixture.store().read().unwrap().unwrap();
    assert_eq!(record.pending_client_info.as_ref(), Some(&staged));
    assert_eq!(
        record.client_info, signed_in.client_info,
        "the signed-in client keeps serving refreshes"
    );
    assert_eq!(record.refresh_token, signed_in.refresh_token);

    // Clearing "all" for the staged flow drops the staged client only.
    flow.invalidate_credentials(maho_ext_mcp::auth::oauth_provider::CredentialScope::All)
        .unwrap();
    let record = fixture.store().read().unwrap().unwrap();
    assert!(record.pending_client_info.is_none());
    assert_eq!(record.client_info, signed_in.client_info);
    assert_eq!(record.refresh_token, signed_in.refresh_token);
}

/// senpi#6339: a flow in flight reuses the registration staged for its own redirect URI, not the signed-in client.
#[tokio::test]
async fn a_flow_in_flight_reuses_the_registration_staged_for_its_redirect() {
    let fixture = fixture().await;
    sign_in_registered(&fixture).await;
    let mut flow = fixture.provider(None);
    flow.require_registered_redirect = true;
    flow.save_client_information(
        json!({"client_id": "staged-client", "redirect_uris": ["http://127.0.0.1:8123/callback"]}),
        Some(&fixture.issuer),
    )
    .unwrap();
    let metadata = json!({"token_endpoint_auth_methods_supported": ["none"]});
    let reused = flow
        .client_information_async(&metadata)
        .await
        .unwrap()
        .expect("a registration");
    assert_eq!(reused["client_id"], "staged-client");
    // A provider that is not in that flow keeps using the signed-in client.
    let mut idle = fixture.provider(None);
    idle.require_registered_redirect = false;
    let signed_in = idle
        .client_information_async(&metadata)
        .await
        .unwrap()
        .expect("the stored registration");
    assert_eq!(signed_in["client_id"], "registered-1");
}

/// senpi#6339: a completed exchange promotes the staged client and replaces the old grant with the flow's.
#[tokio::test]
async fn a_completed_exchange_promotes_the_staged_client() {
    let fixture = fixture().await;
    sign_in_registered(&fixture).await;
    let mut flow = fixture.provider(None);
    flow.require_registered_redirect = true;
    flow.save_client_information(
        json!({"client_id": "staged-client", "redirect_uris": ["http://127.0.0.1:8123/callback"]}),
        Some(&fixture.issuer),
    )
    .unwrap();
    // The signed-in grant's tokens must not short-circuit this flow: it is a re-registration of its own client.
    let begin = begin_authorization_forced(&mut flow, &fixture.client)
        .await
        .unwrap();
    let state = begin
        .authorization_url
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1
        .into_owned();
    complete_authorization(
        &mut flow,
        &format!("http://127.0.0.1:8123/callback?code=code&state={state}"),
        &fixture.client,
    )
    .await
    .unwrap();
    let record = fixture.store().read().unwrap().unwrap();
    assert!(record.pending_client_info.is_none());
    assert_eq!(
        record
            .client_info
            .as_ref()
            .and_then(|info| info.get("client_id"))
            .and_then(serde_json::Value::as_str),
        Some("staged-client")
    );
    // The promotion happens in the write that saves the exchange's tokens, so the refresh token it issued is kept.
    assert_eq!(record.refresh_token.as_deref(), Some("new-refresh"));
    assert_eq!(record.access_token.as_deref(), Some("new-access"));
}

/// The `state` of an authorization URL.
fn state_of(url: &url::Url) -> String {
    url.query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1
        .into_owned()
}

/// The pasted answer of a sign-in whose redirect URI is the fixture's.
fn answer(state: &str) -> String {
    format!("http://127.0.0.1:8123/callback?code=code&state={state}")
}

/// senpi#7859 (`classifyTokenRefusal`): the authorization server's own `error` decides what a refused exchange
/// discards. A refused client cannot sign in again, so even a first sign-in's registration (stored directly, not
/// staged) is dropped, and the spent verifier goes with it.
#[tokio::test]
async fn a_refused_client_on_a_first_sign_in_is_dropped_with_the_spent_verifier() {
    let fixture = fixture().await;
    let mut provider = fixture.provider(None);
    provider.require_registered_redirect = true;
    let begin = begin_authorization(&mut provider, &fixture.client)
        .await
        .unwrap();
    let state = state_of(&begin.authorization_url.unwrap());
    let record = fixture.store().read().unwrap().unwrap();
    assert!(
        record.client_info.is_some() && record.pending_client_info.is_none(),
        "a first sign-in stores its registration directly"
    );

    fixture.set(|idp| idp.token_refusal = Some("invalid_client".into()));
    let refused = complete_authorization(&mut provider, &answer(&state), &fixture.client).await;
    assert!(matches!(
        refused,
        Err(OAuthRequestError::Flow(ref error)) if error.oauth_kind == OAuthFailureKind::ExpiredCode
    ));
    let record = fixture.store().read().unwrap().unwrap_or_default();
    assert!(
        record.client_info.is_none(),
        "the refused client is dropped"
    );
    assert!(record.code_verifier.is_none());
    assert!(record.authorization_flow.is_none());
}

/// senpi#7827: a refused code (`invalid_grant`) is spent, and the exchange leaves the signed-in grant and its client
/// alone.
#[tokio::test]
async fn a_refused_code_spends_the_verifier_and_leaves_the_signed_in_grant_alone() {
    let fixture = fixture().await;
    sign_in_registered(&fixture).await;
    let signed_in = fixture.store().read().unwrap().unwrap();
    let mut provider = fixture.provider(None);
    let begin = begin_authorization_forced(&mut provider, &fixture.client)
        .await
        .unwrap();
    let state = state_of(&begin.authorization_url.unwrap());
    let before = token_hits(&fixture);

    fixture.set(|idp| idp.token_refusal = Some("invalid_grant".into()));
    let refused = complete_authorization(&mut provider, &answer(&state), &fixture.client).await;
    assert!(matches!(
        refused,
        Err(OAuthRequestError::Flow(ref error)) if error.oauth_kind == OAuthFailureKind::ExpiredCode
    ));
    assert_eq!(
        token_hits(&fixture),
        before + 1,
        "the refused code reached the token endpoint once"
    );
    let record = fixture.store().read().unwrap().unwrap();
    assert_eq!(record.access_token, signed_in.access_token);
    assert_eq!(record.refresh_token, signed_in.refresh_token);
    assert_eq!(record.client_info, signed_in.client_info);
    assert!(
        record.code_verifier.is_none(),
        "the spent verifier is cleared"
    );
    assert!(record.authorization_flow.is_none());
}

/// senpi#6339: a registration staged by an abandoned sign-in must not hide the client a later sign-in authorized with.
#[tokio::test]
async fn a_stale_staged_registration_does_not_hide_the_client_the_sign_in_authorized_with() {
    let fixture = fixture().await;
    sign_in_registered(&fixture).await;
    fixture
        .store()
        .update(|current| {
            let mut record = current.unwrap();
            record.pending_client_info = Some(json!({
                "client_id": "stale-client",
                "redirect_uris": ["http://127.0.0.1:9/callback"],
            }));
            Some(record)
        })
        .unwrap();
    let mut provider = fixture.provider(Some("static-client"));
    let begin = begin_authorization_forced(&mut provider, &fixture.client)
        .await
        .unwrap();
    let state = state_of(&begin.authorization_url.unwrap());
    complete_authorization(&mut provider, &answer(&state), &fixture.client)
        .await
        .unwrap();
    let record = fixture.store().read().unwrap().unwrap();
    assert_eq!(record.access_token.as_deref(), Some("new-access"));
    assert_eq!(
        record
            .pending_client_info
            .as_ref()
            .and_then(|info| info["client_id"].as_str()),
        Some("stale-client"),
        "the abandoned staging is left for its own sign-in"
    );
}

/// senpi#6339 / senpi#7859: a sign-in for a redirect URI the signed-in client does not name registers a new client and
/// stages it. The process that finishes the sign-in redeems with the client the flow recorded, found by its id, and
/// the promotion keeps the refresh token that exchange issued.
#[tokio::test]
async fn a_staged_registration_is_redeemed_and_promoted_by_the_process_that_finishes_the_sign_in() {
    let fixture = fixture().await;
    sign_in_registered(&fixture).await;
    let signed_in = fixture.store().read().unwrap().unwrap();

    let mut command = fixture.provider(None);
    command.require_registered_redirect = true;
    command.redirect_url = Some("http://127.0.0.1:9123/callback".into());
    let begin = begin_authorization_forced(&mut command, &fixture.client)
        .await
        .unwrap();
    assert!(begin.authorization_url.is_some());
    assert_eq!(
        fixture.idp.lock().unwrap().registrations,
        2,
        "the signed-in client does not name the new redirect, so the sign-in registers again"
    );
    let record = fixture.store().read().unwrap().unwrap();
    assert_eq!(
        record.client_info, signed_in.client_info,
        "the signed-in client keeps serving refreshes"
    );
    assert_eq!(
        record
            .pending_client_info
            .as_ref()
            .and_then(|info| info["client_id"].as_str()),
        Some("registered-2")
    );

    // Another process finishes the sign-in: nothing of the flow is in memory, and its redirect URI differs.
    let mut finisher = fixture.provider(None);
    finisher.require_registered_redirect = true;
    finisher.redirect_url = Some("http://127.0.0.1:0/callback".into());
    maho_ext_mcp::auth::oauth::finish_authorization(&finisher, "code", None, &fixture.client)
        .await
        .unwrap();
    let record = fixture.store().read().unwrap().unwrap();
    assert!(record.pending_client_info.is_none());
    assert_eq!(
        record
            .client_info
            .as_ref()
            .and_then(|info| info["client_id"].as_str()),
        Some("registered-2")
    );
    assert_eq!(
        record.refresh_token.as_deref(),
        Some("new-refresh"),
        "the promotion keeps the exchange's own refresh token"
    );
    assert_eq!(record.access_token.as_deref(), Some("new-access"));
}

/// senpi#6339: a refused staged client is dropped, and the signed-in client and its grant stay.
#[tokio::test]
async fn a_refused_staged_client_is_dropped_and_the_signed_in_grant_stays() {
    let fixture = fixture().await;
    sign_in_registered(&fixture).await;
    let signed_in = fixture.store().read().unwrap().unwrap();
    let mut command = fixture.provider(None);
    command.require_registered_redirect = true;
    command.redirect_url = Some("http://127.0.0.1:9123/callback".into());
    let begin = begin_authorization_forced(&mut command, &fixture.client)
        .await
        .unwrap();
    let state = state_of(&begin.authorization_url.unwrap());

    fixture.set(|idp| idp.token_refusal = Some("invalid_client".into()));
    let refused = complete_authorization(
        &mut command,
        &format!("http://127.0.0.1:9123/callback?code=code&state={state}"),
        &fixture.client,
    )
    .await;
    assert!(
        refused.is_err(),
        "the authorization server refused the client"
    );
    let record = fixture.store().read().unwrap().unwrap();
    assert!(record.pending_client_info.is_none());
    assert_eq!(record.client_info, signed_in.client_info);
    assert_eq!(record.access_token, signed_in.access_token);
    assert_eq!(record.refresh_token, signed_in.refresh_token);
    assert!(record.code_verifier.is_none());
}

/// RFC 9207: a sign-in recorded without its authorization server document discovers again, and discovery may name
/// only the authorization server the sign-in redirected to.
#[tokio::test]
async fn a_rediscovery_naming_another_authorization_server_is_refused_before_the_token_endpoint() {
    let fixture = fixture().await;
    let mut provider = fixture.provider(Some("static-client"));
    begin_authorization(&mut provider, &fixture.client)
        .await
        .unwrap();
    fixture
        .store()
        .update(|current| {
            let mut record = current.unwrap();
            let flow = record
                .authorization_flow
                .as_mut()
                .expect("the sign-in recorded its flow");
            flow.authorization_server_metadata = None;
            flow.issuer = "https://recorded-authorization-server.invalid".into();
            Some(record)
        })
        .unwrap();
    let finisher = fixture.provider(Some("static-client"));
    let before = token_hits(&fixture);
    terminal_needs_auth(
        maho_ext_mcp::auth::oauth::finish_authorization(&finisher, "code", None, &fixture.client)
            .await,
    );
    assert_eq!(token_hits(&fixture), before);
}

/// senpi#6339: re-saving the client the grant is signed in with merges the new fields over the stored registration
/// instead of discarding them.
#[tokio::test]
async fn re_saving_the_signed_in_client_merges_the_new_fields() {
    let fixture = fixture().await;
    sign_in_registered(&fixture).await;
    let signed_in = fixture
        .store()
        .read()
        .unwrap()
        .unwrap()
        .client_info
        .expect("the sign-in registered a client");
    let client_id = signed_in["client_id"].as_str().unwrap().to_owned();
    let mut flow = fixture.provider(None);
    flow.require_registered_redirect = true;
    flow.save_client_information(
        json!({"client_id": client_id, "client_secret": "rotated-secret"}),
        Some(&fixture.issuer),
    )
    .unwrap();
    let record = fixture.store().read().unwrap().unwrap();
    let kept = record
        .client_info
        .expect("the registration stays signed in");
    assert_eq!(kept["client_secret"], "rotated-secret");
    assert_eq!(kept["issuer"], fixture.issuer.as_str());
    assert_eq!(kept["redirect_uris"], signed_in["redirect_uris"]);
    assert!(record.pending_client_info.is_none());
}

/// senpi#7827: spending one flow's verifier never clears the verifier another flow stored after it.
#[tokio::test]
async fn spending_one_flows_verifier_leaves_the_other_flows_in_the_store() {
    let fixture = fixture().await;
    let mut approving = fixture.provider(Some("static-client"));
    begin_authorization(&mut approving, &fixture.client)
        .await
        .unwrap();
    let mut other = fixture.provider(Some("static-client"));
    begin_authorization(&mut other, &fixture.client)
        .await
        .unwrap();
    let other_verifier = other.code_verifier().unwrap();

    approving
        .invalidate_credentials(maho_ext_mcp::auth::oauth_provider::CredentialScope::Verifier)
        .unwrap();
    let record = fixture.store().read().unwrap().unwrap();
    assert_eq!(
        record.code_verifier.as_deref(),
        Some(other_verifier.as_str())
    );
    assert!(
        record.authorization_flow.is_some(),
        "the other flow's record stays with its verifier"
    );

    other
        .invalidate_credentials(maho_ext_mcp::auth::oauth_provider::CredentialScope::Verifier)
        .unwrap();
    let record = fixture.store().read().unwrap().unwrap();
    assert!(record.code_verifier.is_none());
    assert!(record.authorization_flow.is_none());
}

/// senpi#7859: an answer for a client this provider does not hold never reaches the token endpoint.
#[tokio::test]
async fn an_answer_for_a_client_this_provider_does_not_hold_is_refused_before_the_token_endpoint() {
    let fixture = fixture().await;
    let mut provider = fixture.provider(Some("static-client"));
    begin_authorization(&mut provider, &fixture.client)
        .await
        .unwrap();
    let finisher = fixture.provider(Some("another-client"));
    let before = token_hits(&fixture);
    terminal_needs_auth(
        maho_ext_mcp::auth::oauth::finish_authorization(&finisher, "code", None, &fixture.client)
            .await,
    );
    assert_eq!(token_hits(&fixture), before);
}

/// Upstream `selectClient`: a client this run configures wins over every stored registration, so a registration an
/// abandoned sign-in left staged for the same redirect never masks it.
#[tokio::test]
async fn a_configured_client_is_not_masked_by_a_stale_staged_registration() {
    let fixture = fixture().await;
    sign_in_registered(&fixture).await;
    let mut configured = fixture.provider(Some("static-client"));
    configured.require_registered_redirect = true;
    configured
        .save_client_information(
            json!({"client_id": "stale-client", "redirect_uris": ["http://127.0.0.1:8123/callback"]}),
            Some(&fixture.issuer),
        )
        .unwrap();
    let metadata = json!({"token_endpoint_auth_methods_supported": ["none"]});
    let chosen = configured
        .client_information_async(&metadata)
        .await
        .unwrap()
        .expect("the configured client");
    assert_eq!(chosen["client_id"], "static-client");
}

/// senpi#6339: a refusal names the client it refused, so a stale staged registration neither shields a refused
/// signed-in client nor is dropped in its place.
#[tokio::test]
async fn a_refused_signed_in_client_is_dropped_while_a_stale_staged_registration_stays() {
    let fixture = fixture().await;
    sign_in_registered(&fixture).await;
    fixture
        .store()
        .update(|current| {
            let mut record = current.unwrap();
            record.client_info = Some(json!({
                "client_id": "signed-in",
                "redirect_uris": ["http://127.0.0.1:8123/callback"],
                "issuer": fixture.issuer,
            }));
            record.pending_client_info = Some(json!({
                "client_id": "stale-client",
                "redirect_uris": ["http://127.0.0.1:9/callback"],
            }));
            Some(record)
        })
        .unwrap();
    let mut provider = fixture.provider(None);
    provider.require_registered_redirect = true;
    let begin = begin_authorization_forced(&mut provider, &fixture.client)
        .await
        .unwrap();
    let state = state_of(&begin.authorization_url.unwrap());

    fixture.set(|idp| idp.token_refusal = Some("invalid_client".into()));
    let refused = complete_authorization(&mut provider, &answer(&state), &fixture.client).await;
    assert!(
        refused.is_err(),
        "the authorization server refused the client"
    );
    let record = fixture.store().read().unwrap().unwrap();
    assert!(
        record.client_info.is_none(),
        "the refused client is dropped"
    );
    assert_eq!(
        record
            .pending_client_info
            .as_ref()
            .and_then(|info| info["client_id"].as_str()),
        Some("stale-client")
    );
    assert_eq!(record.access_token.as_deref(), Some("new-access"));
}

/// senpi#6339: the refused client is found by its id, so a finisher that is not in the staged flow still drops the
/// staged registration and leaves the signed-in client alone.
#[tokio::test]
async fn a_refused_staged_client_is_dropped_by_a_finisher_that_is_not_in_flight() {
    let fixture = fixture().await;
    sign_in_registered(&fixture).await;
    let signed_in = fixture.store().read().unwrap().unwrap();
    let mut command = fixture.provider(None);
    command.require_registered_redirect = true;
    command.redirect_url = Some("http://127.0.0.1:9123/callback".into());
    begin_authorization_forced(&mut command, &fixture.client)
        .await
        .unwrap();

    fixture.set(|idp| idp.token_refusal = Some("invalid_client".into()));
    let finisher = fixture.provider(None);
    let refused =
        maho_ext_mcp::auth::oauth::finish_authorization(&finisher, "code", None, &fixture.client)
            .await;
    assert!(
        refused.is_err(),
        "the authorization server refused the client"
    );
    let record = fixture.store().read().unwrap().unwrap();
    assert!(record.pending_client_info.is_none());
    assert_eq!(record.client_info, signed_in.client_info);
}
/// senpi#7859 (`oauth-refresh-classification.test.ts`): what a refused refresh drops follows the RFC 6749 section 5.2
/// code. A spent grant loses its tokens and keeps the registration; a refused client loses both; any other refusal
/// keeps the record and asks for a new sign-in; a temporary failure is retried and drops nothing.
#[tokio::test]
async fn a_refused_refresh_drops_only_what_its_rfc_code_says() {
    for (code, expect_kind, keeps_client, keeps_tokens) in [
        ("invalid_grant", OAuthFailureKind::InvalidGrant, true, false),
        ("invalid_token", OAuthFailureKind::InvalidGrant, true, false),
        ("invalid_client", OAuthFailureKind::NeedsAuth, false, false),
        (
            "unauthorized_client",
            OAuthFailureKind::NeedsAuth,
            false,
            false,
        ),
        ("invalid_request", OAuthFailureKind::NeedsAuth, true, true),
        (
            "temporarily_unavailable",
            OAuthFailureKind::Transient,
            true,
            true,
        ),
    ] {
        let fixture = fixture().await;
        sign_in_registered(&fixture).await;
        let signed_in = fixture.store().read().unwrap().expect("signed in");
        assert!(signed_in.client_info.is_some(), "{code}: a registration");
        expire_soon(&fixture, |_| {});
        fixture.set(|idp| idp.token_error = Some(code));

        let refused = refresh_manager(&fixture).refresh().await;
        let Err(OAuthRequestError::Flow(error)) = refused else {
            panic!("{code}: expected a refusal");
        };
        assert_eq!(error.oauth_kind, expect_kind, "{code}");
        assert_eq!(
            error.terminal,
            expect_kind != OAuthFailureKind::Transient,
            "{code}"
        );
        if expect_kind != OAuthFailureKind::Transient {
            // The server's own code is a structured field and still named in the message.
            assert_eq!(error.oauth_error.as_deref(), Some(code), "{code}");
            assert!(
                error.error.message.contains(code),
                "{code}: the code stays in the message: {}",
                error.error.message
            );
        }

        let record = fixture
            .store()
            .read()
            .unwrap()
            .expect("{code}: the record stays");
        if keeps_client {
            assert_eq!(
                record.client_info, signed_in.client_info,
                "{code}: the registration survives"
            );
        } else {
            assert!(
                record.client_info.is_none(),
                "{code}: a refused client cannot sign in again"
            );
        }
        if keeps_tokens {
            assert_eq!(
                record.refresh_token, signed_in.refresh_token,
                "{code}: the grant is untouched"
            );
            assert_eq!(record.access_token, signed_in.access_token, "{code}");
        } else {
            assert!(record.refresh_token.is_none(), "{code}: the grant is spent");
            assert!(record.access_token.is_none(), "{code}");
        }
    }
}

/// senpi#7859: an answer whose `error_description` never becomes part of the code, and a status-only answer is
/// transient rather than a refusal that needs a new sign-in.
#[tokio::test]
async fn a_refusal_keeps_its_description_beside_the_code_and_a_status_only_answer_is_transient() {
    // Two fixtures in one test: neither local may be called `fixture`, or its own initializer (and the second one)
    // would resolve to the local binding instead of the constructor (`fixture()`).
    let refused = fixture().await;
    sign_in_registered(&refused).await;
    expire_soon(&refused, |_| {});
    refused.set(|idp| idp.token_error = Some("invalid_request"));

    let Err(OAuthRequestError::Flow(error)) = refresh_manager(&refused).refresh().await else {
        panic!("expected a refusal");
    };
    assert_eq!(error.oauth_error.as_deref(), Some("invalid_request"));
    assert_eq!(
        error.oauth_error_description.as_deref(),
        Some("refused by the fixture")
    );

    // An answer that names no RFC 6749 code is the server being unavailable, not a refusal: it is retried and keeps
    // the grant.
    let status_only = fixture().await;
    sign_in_registered(&status_only).await;
    let signed_in = status_only.store().read().unwrap().expect("signed in");
    expire_soon(&status_only, |_| {});
    status_only.set(|idp| idp.token_failure_without_code = true);
    let Err(OAuthRequestError::Flow(error)) = refresh_manager(&status_only).refresh().await else {
        panic!("expected a refusal");
    };
    assert_eq!(error.oauth_kind, OAuthFailureKind::Transient);
    assert!(!error.terminal);
    assert_eq!(error.oauth_error, None, "an answer with no code names none");
    let record = status_only
        .store()
        .read()
        .unwrap()
        .expect("the record stays");
    assert_eq!(record.refresh_token, signed_in.refresh_token);
}

/// senpi#7859: the code exchange now classifies the server's answer by its raw RFC 6749 section 5.2 `error` instead of
/// only an `errorCode`-shaped value, so `invalid_grant` no longer reads as a transient failure the flow retries. A
/// refused exchange still retires the code and keeps the registration, for every terminal code.
#[tokio::test]
async fn a_refused_code_exchange_reads_the_servers_rfc_code() {
    for code in [
        "invalid_grant",
        "invalid_token",
        "invalid_client",
        "unauthorized_client",
    ] {
        let fixture = fixture().await;
        let mut provider = fixture.provider(Some("static-client"));
        let begin = begin_authorization(&mut provider, &fixture.client)
            .await
            .unwrap();
        let state = begin
            .authorization_url
            .unwrap()
            .query_pairs()
            .find(|(key, _)| key == "state")
            .unwrap()
            .1
            .into_owned();
        fixture.set(|idp| idp.token_error = Some(code));

        let refused = complete_authorization(
            &mut provider,
            &format!("http://127.0.0.1:8123/callback?code=code&state={state}"),
            &fixture.client,
        )
        .await;
        let Err(OAuthRequestError::Flow(error)) = refused else {
            panic!("{code}: expected a refusal");
        };
        // Before senpi#7859 an `error`-only body read as Transient here, so the refusal was retried instead of retired.
        assert_eq!(
            error.oauth_kind,
            OAuthFailureKind::ExpiredCode,
            "{code}: a refused exchange retires the code"
        );
        assert!(error.terminal, "{code}");
        // ... and the server's own answer stays readable on the reported failure.
        assert_eq!(error.oauth_error.as_deref(), Some(code), "{code}");
        assert_eq!(
            error.oauth_error_description.as_deref(),
            Some("refused by the fixture"),
            "{code}"
        );
    }
}
