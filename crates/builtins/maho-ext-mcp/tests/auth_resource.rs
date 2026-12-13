use axum::{
    Form, Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use maho_ext_mcp::auth::{
    oauth::{
        OAuthRequestError, add_resource_param, begin_authorization, client_credentials_grant,
        finish_authorization, normalize_resource_url,
    },
    oauth_errors::OAuthFailureKind,
    oauth_provider::McpOAuthProvider,
    oauth_refresh::McpRefreshManager,
    token_store::{McpStoredAuth, McpTokenStore},
};
use serde_json::json;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

type FormPairs = Vec<(String, String)>;

struct Fixture {
    base: String,
    forms: UnboundedReceiver<FormPairs>,
    hits: Arc<Mutex<Vec<String>>>,
    scopes: Arc<Mutex<Option<Vec<String>>>>,
    task: tokio::task::JoinHandle<()>,
    /// The resource the document names, shared with the app state.
    named: Arc<Mutex<Option<String>>>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Fixture {
    fn hits(&self) -> Vec<String> {
        self.hits.lock().expect("test fixture").clone()
    }
    fn set_scopes(&self, scopes: Option<Vec<String>>) {
        *self.scopes.lock().expect("test fixture") = scopes;
    }
}

#[derive(Clone)]
struct AppState {
    forms: UnboundedSender<FormPairs>,
    hits: Arc<Mutex<Vec<String>>>,
    /// This fixture server's origin, echoed as the `authorization_servers` entry.
    base: String,
    /// The `resource` the protected resource metadata names, if the server publishes any. A test may change it
    /// mid-flow to prove the exchange still sends what the authorization request carried.
    resource: Arc<Mutex<Option<String>>>,
    /// `scopes_supported` of that metadata.
    scopes: Arc<Mutex<Option<Vec<String>>>>,
}

async fn record(state: &AppState, path: &str) {
    state
        .hits
        .lock()
        .expect("test fixture")
        .push(path.to_owned());
}

async fn token(
    State(state): State<AppState>,
    Form(form): Form<FormPairs>,
) -> Json<serde_json::Value> {
    record(&state, "/token").await;
    state.forms.send(form).expect("test fixture");
    Json(
        json!({"access_token":"fixture-new","refresh_token":"fixture-next","token_type":"Bearer","expires_in":3600}),
    )
}

async fn register(State(state): State<AppState>) -> Json<serde_json::Value> {
    record(&state, "/register").await;
    Json(json!({"client_id": "registered-client"}))
}

async fn authorize(State(state): State<AppState>) -> Response {
    record(&state, "/authorize").await;
    StatusCode::OK.into_response()
}

async fn protected_resource(State(state): State<AppState>) -> Response {
    record(&state, "/.well-known/oauth-protected-resource").await;
    let Some(resource) = state.resource.lock().expect("test fixture").clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut metadata = json!({
        "resource": resource,
        "authorization_servers": [state.base],
    });
    if let Some(scopes) = state.scopes.lock().expect("test fixture").clone() {
        metadata["scopes_supported"] = json!(scopes);
    }
    Json(metadata).into_response()
}

async fn fixture() -> Fixture {
    fixture_with(None).await
}

/// What the protected resource metadata names as `resource`.
enum Named {
    /// The server's own origin, spelled without a path or trailing slash.
    Origin,
    Exact(&'static str),
}

/// `Some` publishes protected resource metadata naming that resource; `None` answers 404, i.e. no metadata at all.
async fn fixture_with(named: Option<Named>) -> Fixture {
    fixture_with_named_resource(move |base| match named {
        None => None,
        Some(Named::Origin) => Some(base.to_owned()),
        Some(Named::Exact(resource)) => Some(resource.to_owned()),
    })
    .await
}

/// A fixture whose protected-resource document names what `named` computes from the fixture's own origin.
async fn fixture_with_named_resource(named: impl FnOnce(&str) -> Option<String>) -> Fixture {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test fixture");
    let base = format!("http://{}", listener.local_addr().expect("test fixture"));
    let (forms, receiver) = unbounded_channel();
    let hits: Arc<Mutex<Vec<String>>> = Arc::default();
    let named_cell: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let named_resource = named(&base);
    let scopes: Arc<Mutex<Option<Vec<String>>>> = Arc::default();
    *named_cell.lock().expect("test fixture") = named_resource;
    let metadata = {
        let base = base.clone();
        json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
            "registration_endpoint": format!("{base}/register"),
            "code_challenge_methods_supported": ["S256"],
        })
    };
    let app = Router::new()
        .route(
            "/.well-known/oauth-authorization-server",
            get(move || {
                let metadata = metadata.clone();
                async move { Json(metadata) }
            }),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource),
        )
        .route("/authorize", get(authorize))
        .route("/register", post(register))
        .route("/token", post(token))
        .with_state(AppState {
            forms,
            hits: hits.clone(),
            base: base.clone(),
            resource: named_cell.clone(),
            scopes: scopes.clone(),
        });
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("test fixture");
    });
    Fixture {
        base,
        forms: receiver,
        hits,
        scopes,
        task,
        named: named_cell,
    }
}

fn provider(root: &std::path::Path, name: &str, url: &str) -> McpOAuthProvider {
    let mut provider = McpOAuthProvider::new(McpTokenStore::new(root, name, url));
    provider.require_https = false;
    provider.client_id = Some("fixture-client".into());
    provider.redirect_url = Some("http://127.0.0.1:9/callback".into());
    provider
}

async fn next_form(fixture: &mut Fixture) -> FormPairs {
    tokio::time::timeout(Duration::from_secs(5), fixture.forms.recv())
        .await
        .expect("test fixture")
        .expect("test fixture")
}

fn resources(form: &FormPairs) -> Vec<&str> {
    form.iter()
        .filter(|(key, _)| key == "resource")
        .map(|(_, value)| value.as_str())
        .collect()
}

#[test]
fn resource_normalization_table() {
    for (input, expected) in [
        ("https://a.test", "https://a.test"),
        ("https://a.test/mcp/?t=1#f", "https://a.test/mcp"),
        ("https://a.test/mcp//", "https://a.test/mcp/"),
        ("https://a.test/mcp", "https://a.test/mcp"),
        ("not a url", "not a url"),
    ] {
        assert_eq!(normalize_resource_url(input), expected, "{input}");
    }
}

fn pairs(items: &[(&str, &str)]) -> FormPairs {
    items
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn resource_param_replaces_first_dedups_or_appends() {
    let mut form = pairs(&[
        ("a", "1"),
        ("resource", "old"),
        ("b", "2"),
        ("resource", "dup"),
        ("c", "3"),
    ]);
    add_resource_param(&mut form, "new");
    assert_eq!(
        form,
        pairs(&[("a", "1"), ("resource", "new"), ("b", "2"), ("c", "3")])
    );
    let mut form = pairs(&[("a", "1")]);
    add_resource_param(&mut form, "new");
    assert_eq!(form, pairs(&[("a", "1"), ("resource", "new")]));
}

#[tokio::test]
async fn resource_is_sent_on_authorize_exchange_refresh_and_client_credentials() {
    let mut fixture = fixture().await;
    let root = tempfile::tempdir().expect("test fixture");
    let client = reqwest::Client::new();
    let server_url = format!("{}/mcp/?t=1#f", fixture.base);
    let expected = format!("{}/mcp", fixture.base);

    let mut provider = provider(root.path(), "resource", &server_url);
    let begin = begin_authorization(&mut provider, &client)
        .await
        .expect("test fixture");
    let authorization = begin.authorization_url.expect("test fixture");
    let sent: Vec<_> = authorization
        .query_pairs()
        .filter(|(key, _)| key == "resource")
        .collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].1, expected);

    finish_authorization(&provider, "fixture-code", None, &client)
        .await
        .expect("test fixture");
    assert_eq!(
        resources(&next_form(&mut fixture).await),
        [expected.as_str()]
    );

    // Refresh: the stored resource wins over the computed one.
    let store = provider.store.clone();
    store
        .update(|record| {
            let mut record = record.unwrap_or_default();
            record.expires_at = Some(0.0);
            record.resource = Some("https://stored.test/resource".into());
            Some(record)
        })
        .expect("test fixture");
    let manager = McpRefreshManager::new(
        std::sync::Arc::new(self::provider(root.path(), "resource", &server_url)),
        client.clone(),
    );
    manager.force_refresh().await.expect("test fixture");
    let form = next_form(&mut fixture).await;
    assert!(form.contains(&("grant_type".into(), "refresh_token".into())));
    assert_eq!(resources(&form), ["https://stored.test/resource"]);

    // Refresh without a stored resource uses the computed one.
    store
        .write(McpStoredAuth {
            access_token: Some("a".into()),
            refresh_token: Some("r".into()),
            expires_at: Some(0.0),
            issuer: Some(fixture.base.clone()),
            ..Default::default()
        })
        .expect("test fixture");
    manager.force_refresh().await.expect("test fixture");
    assert_eq!(
        resources(&next_form(&mut fixture).await),
        [expected.as_str()]
    );

    client_credentials_grant(&provider, &client)
        .await
        .expect("test fixture");
    let form = next_form(&mut fixture).await;
    assert!(form.contains(&("grant_type".into(), "client_credentials".into())));
    assert_eq!(resources(&form), [expected.as_str()]);
}

fn failure_kind(error: &OAuthRequestError) -> Option<OAuthFailureKind> {
    match error {
        OAuthRequestError::Flow(flow) => Some(flow.oauth_kind),
        _ => None,
    }
}

#[tokio::test]
async fn metadata_naming_another_service_is_refused_before_registering_or_authorizing() {
    let mut fixture = fixture_with(Some(Named::Exact("https://other.test/api"))).await;
    let root = tempfile::tempdir().expect("test fixture");
    let client = reqwest::Client::new();
    // No configured client: without the check the flow would register one and produce an authorization URL.
    let mut provider = provider(root.path(), "mismatch", &format!("{}/mcp", fixture.base));
    provider.client_id = None;

    let error = match begin_authorization(&mut provider, &client).await {
        Err(error) => error,
        Ok(_) => panic!("metadata naming another service must be refused"),
    };
    assert_eq!(
        failure_kind(&error),
        Some(OAuthFailureKind::ResourceMismatch)
    );
    assert!(
        error.to_string().contains("https://other.test/api"),
        "{error}"
    );
    // Nothing was registered, nothing was authorized, and no grant was stored.
    let hits = fixture.hits();
    assert!(!hits.iter().any(|hit| hit == "/register"), "{hits:?}");
    assert!(!hits.iter().any(|hit| hit == "/authorize"), "{hits:?}");
    assert!(provider.store.read().expect("test fixture").is_none());
    assert!(
        fixture.forms.try_recv().is_err(),
        "no token request was made"
    );
}

#[tokio::test]
async fn the_metadata_resource_is_sent_verbatim_on_authorize_exchange_and_refresh() {
    // The metadata names the bare origin, which is not what `normalize_resource_url` computes for `/mcp`.
    let mut fixture = fixture_with(Some(Named::Origin)).await;
    let named = fixture.base.clone();
    let root = tempfile::tempdir().expect("test fixture");
    let client = reqwest::Client::new();
    let server_url = format!("{named}/mcp");
    let mut provider = provider(root.path(), "verbatim", &server_url);

    let begin = begin_authorization(&mut provider, &client)
        .await
        .expect("test fixture");
    let authorization = begin.authorization_url.expect("test fixture");
    let sent: Vec<_> = authorization
        .query_pairs()
        .filter(|(key, _)| key == "resource")
        .map(|(_, value)| value)
        .collect();
    assert_eq!(
        sent,
        std::slice::from_ref(&named),
        "authorize carries the metadata resource"
    );

    finish_authorization(&provider, "fixture-code", None, &client)
        .await
        .expect("test fixture");
    assert_eq!(
        resources(&next_form(&mut fixture).await),
        [named.as_str()],
        "the exchange carries the same resource"
    );
    assert_eq!(
        provider
            .store
            .read()
            .expect("test fixture")
            .and_then(|record| record.resource),
        Some(named.clone())
    );

    // A grant stored with the slash spelling is rewritten to the metadata's exact string.
    provider
        .store
        .update(|record| {
            let mut record = record.unwrap_or_default();
            record.expires_at = Some(0.0);
            record.resource = Some(format!("{named}/"));
            Some(record)
        })
        .expect("test fixture");
    let manager = McpRefreshManager::new(
        std::sync::Arc::new(self::provider(root.path(), "verbatim", &server_url)),
        client.clone(),
    );
    manager.force_refresh().await.expect("test fixture");
    let form = next_form(&mut fixture).await;
    assert!(form.contains(&("grant_type".into(), "refresh_token".into())));
    assert_eq!(resources(&form), [named.as_str()]);
    assert_eq!(
        manager
            .provider()
            .store
            .read()
            .expect("test fixture")
            .and_then(|record| record.resource),
        Some(named.clone())
    );
}

#[tokio::test]
async fn the_metadata_scopes_are_requested_when_no_scope_is_configured() {
    let fixture = fixture_with(Some(Named::Origin)).await;
    let root = tempfile::tempdir().expect("test fixture");
    let client = reqwest::Client::new();
    // Each provider names a distinct server URL, so each discovers the metadata the fixture publishes right then.
    async fn scope_of(provider: &mut McpOAuthProvider, client: &reqwest::Client) -> Option<String> {
        let begin = begin_authorization(provider, client)
            .await
            .expect("test fixture");
        begin
            .authorization_url
            .expect("test fixture")
            .query_pairs()
            .find(|(key, _)| key == "scope")
            .map(|(_, value)| value.into_owned())
    }

    // No `scopes_supported` in the metadata and no configured scope: no scope parameter.
    let mut unscoped = provider(
        root.path(),
        "unscoped",
        &format!("{}/unscoped", fixture.base),
    );
    unscoped.scopes = None;
    assert_eq!(scope_of(&mut unscoped, &client).await, None);

    // `scopes_supported` names the resource's scopes: they are requested.
    fixture.set_scopes(Some(vec!["files:read".into(), "files:write".into()]));
    let mut supported = provider(
        root.path(),
        "supported",
        &format!("{}/supported", fixture.base),
    );
    supported.scopes = None;
    assert_eq!(
        scope_of(&mut supported, &client).await,
        Some("files:read files:write".to_owned())
    );

    // An explicit `oauth.scopes` replaces the server's offer.
    let mut configured = provider(
        root.path(),
        "configured",
        &format!("{}/configured", fixture.base),
    );
    configured.scopes = Some(vec!["configured:only".into()]);
    assert_eq!(
        scope_of(&mut configured, &client).await,
        Some("configured:only".to_owned())
    );
}

/// A server that publishes its protected resource metadata only where its own 401 challenge says, and answers the
/// well-known path with 404.
#[derive(Clone)]
struct Challenged {
    base: String,
    hits: Arc<Mutex<Vec<String>>>,
    task: std::sync::Arc<tokio::task::JoinHandle<()>>,
}
impl Drop for Challenged {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Challenged {
    fn metadata_url(&self) -> String {
        format!("{}/custom/resource-metadata", self.base)
    }
    fn hits(&self) -> Vec<String> {
        self.hits.lock().expect("test fixture").clone()
    }
}

async fn challenged_server() -> Challenged {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test fixture");
    let base = format!("http://{}", listener.local_addr().expect("test fixture"));
    let hits: Arc<Mutex<Vec<String>>> = Arc::default();
    let state = (base.clone(), hits.clone());
    let metadata = {
        let base = base.clone();
        json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
            "code_challenge_methods_supported": ["S256"],
        })
    };
    let challenged_mcp = {
        let metadata_url = format!("{base}/custom/resource-metadata");
        move |Json(body): Json<serde_json::Value>| {
            let metadata_url = metadata_url.clone();
            async move {
                // senpi#7875: the 401 names where this deployment publishes its metadata.
                (
                    StatusCode::UNAUTHORIZED,
                    [(
                        "www-authenticate",
                        format!(
                            r#"Bearer error="invalid_token", resource_metadata="{metadata_url}""#
                        ),
                    )],
                    Json(
                        json!({"jsonrpc":"2.0","id":body["id"],"error":{"code":-32001,"message":"unauthorized"}}),
                    ),
                )
            }
        }
    };
    let app = axum::Router::new()
        .route("/mcp", post(challenged_mcp))
        .route(
            "/custom/resource-metadata",
            get({
                let state = state.clone();
                move || {
                    let (base, hits) = state.clone();
                    async move {
                        hits.lock().expect("test fixture").push("custom".into());
                        Json(json!({
                            "resource": base,
                            "authorization_servers": [base],
                            "scopes_supported": ["from:challenge"],
                        }))
                    }
                }
            }),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get({
                let state = state.clone();
                move || {
                    let (_, hits) = state.clone();
                    async move {
                        hits.lock().expect("test fixture").push("well-known".into());
                        StatusCode::NOT_FOUND
                    }
                }
            }),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(move || {
                let metadata = metadata.clone();
                async move { Json(metadata) }
            }),
        )
        .route("/authorize", get(|| async { StatusCode::OK }));
    let task = std::sync::Arc::new(tokio::spawn(async move {
        axum::serve(listener, app).await.expect("test fixture");
    }));
    Challenged { base, hits, task }
}

#[tokio::test]
async fn the_challenge_metadata_url_is_read_before_the_well_known_one() {
    let server = challenged_server().await;
    let root = tempfile::tempdir().expect("test fixture");
    let client = reqwest::Client::new();
    let server_url = format!("{}/mcp", server.base);
    let mut provider = provider(root.path(), "challenge", &server_url);
    provider.scopes = None;
    // The challenge the server answered the connect with: it names where it publishes its metadata.
    let challenge = format!(
        r#"Bearer error="insufficient_scope", scope="files:write", resource_metadata="{}""#,
        server.metadata_url()
    );
    maho_ext_mcp::auth::oauth::record_challenge(&server_url, Some(&challenge));

    let begin = begin_authorization(&mut provider, &client)
        .await
        .expect("test fixture");
    let authorization = begin.authorization_url.expect("test fixture");
    assert_eq!(server.hits(), ["custom"]);
    let query = |name: &str| {
        authorization
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    assert_eq!(query("resource"), Some(server.base.clone()));
    assert_eq!(query("scope"), Some("from:challenge".to_owned()));
}

#[tokio::test]
async fn without_a_challenge_the_well_known_path_is_read() {
    let server = challenged_server().await;
    let root = tempfile::tempdir().expect("test fixture");
    let client = reqwest::Client::new();
    let server_url = format!("{}/mcp", server.base);
    let mut provider = provider(root.path(), "well-known", &server_url);
    provider.scopes = None;

    // The well-known path answers 404, so there is no metadata to name a resource or a scope.
    let begin = begin_authorization(&mut provider, &client)
        .await
        .expect("test fixture");
    let authorization = begin.authorization_url.expect("test fixture");
    assert_eq!(server.hits(), ["well-known"]);
    assert!(!authorization.query_pairs().any(|(key, _)| key == "scope"));
    assert_eq!(
        authorization
            .query_pairs()
            .find(|(key, _)| key == "resource")
            .map(|(_, value)| value.into_owned()),
        Some(format!("{}/mcp", server.base))
    );
}

#[tokio::test]
async fn a_challenge_url_that_does_not_answer_falls_back_to_the_well_known_path() {
    let server = challenged_server().await;
    let root = tempfile::tempdir().expect("test fixture");
    let client = reqwest::Client::new();
    let server_url = format!("{}/mcp", server.base);
    let mut provider = provider(root.path(), "fallback", &server_url);
    provider.scopes = None;
    maho_ext_mcp::auth::oauth::record_challenge_resource_metadata(
        &server_url,
        Some(&format!("{}/custom/missing", server.base)),
    );

    let begin = begin_authorization(&mut provider, &client)
        .await
        .expect("test fixture");
    let authorization = begin.authorization_url.expect("test fixture");
    assert_eq!(server.hits(), ["well-known"]);
    assert_eq!(
        authorization
            .query_pairs()
            .find(|(key, _)| key == "resource")
            .map(|(_, value)| value.into_owned()),
        Some(format!("{}/mcp", server.base))
    );
}

/// A server whose protected-resource and well-known discovery endpoints both answer 404, so only a configured
/// `oauth.authServerMetadataUrl` can name an authorization server.
async fn undiscoverable_server() -> Challenged {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test fixture");
    let base = format!("http://{}", listener.local_addr().expect("test fixture"));
    let hits: Arc<Mutex<Vec<String>>> = Arc::default();
    let state = (
        base.clone(),
        hits.clone(),
        json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
            "code_challenge_methods_supported": ["S256"],
        }),
    );
    let app = axum::Router::new()
        .route(
            "/as-metadata",
            get({
                let state = state.clone();
                move || {
                    let (_, hits, metadata) = state.clone();
                    async move {
                        hits.lock()
                            .expect("test fixture")
                            .push("as-metadata".into());
                        Json(metadata)
                    }
                }
            }),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get({
                let state = state.clone();
                move || {
                    let (_, hits, _) = state.clone();
                    async move {
                        hits.lock().expect("test fixture").push("well-known".into());
                        StatusCode::NOT_FOUND
                    }
                }
            }),
        )
        .route("/authorize", get(|| async { StatusCode::OK }));
    let task = std::sync::Arc::new(tokio::spawn(async move {
        axum::serve(listener, app).await.expect("test fixture");
    }));
    Challenged { base, hits, task }
}

#[tokio::test]
async fn the_configured_authorization_server_metadata_replaces_discovery() {
    let server = undiscoverable_server().await;
    let root = tempfile::tempdir().expect("test fixture");
    let client = reqwest::Client::new();
    let server_url = format!("{}/mcp", server.base);
    let mut provider = provider(root.path(), "configured-as", &server_url);
    provider.scopes = None;
    provider.auth_server_metadata_url = Some(format!("{}/as-metadata", server.base));

    let begin = begin_authorization(&mut provider, &client)
        .await
        .expect("test fixture");
    let authorization = begin.authorization_url.expect("test fixture");
    // Only the configured document was read: no protected-resource or well-known lookup ran.
    assert_eq!(server.hits(), ["as-metadata"]);
    assert_eq!(authorization.path(), "/authorize");
    assert_eq!(
        authorization
            .query_pairs()
            .find(|(key, _)| key == "resource")
            .map(|(_, value)| value.into_owned()),
        Some(server_url.clone())
    );
}

#[tokio::test]
async fn a_configured_authorization_server_metadata_url_in_the_clear_is_refused() {
    let root = tempfile::tempdir().expect("test fixture");
    let client = reqwest::Client::new();
    let mut provider = provider(root.path(), "cleartext-as", "https://mcp.example.test/mcp");
    provider.auth_server_metadata_url = Some("http://example.com/meta.json".into());

    let error = match begin_authorization(&mut provider, &client).await {
        Err(error) => error,
        Ok(_) => panic!("a cleartext metadata URL off loopback is refused"),
    };
    assert_eq!(failure_kind(&error), Some(OAuthFailureKind::NeedsAuth));
    assert!(
        error
            .to_string()
            .contains("must be https, or http on a loopback host"),
        "{error}"
    );
}

#[tokio::test]
async fn a_configured_authorization_server_metadata_without_an_issuer_is_refused() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test fixture");
    let base = format!("http://{}", listener.local_addr().expect("test fixture"));
    let app = axum::Router::new().route(
        "/as-metadata",
        get(move || async move { Json(json!({"token_endpoint": "http://127.0.0.1:1/token"})) }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.expect("test fixture") });
    let root = tempfile::tempdir().expect("test fixture");
    let client = reqwest::Client::new();
    let mut provider = provider(root.path(), "issuerless-as", &format!("{base}/mcp"));
    provider.auth_server_metadata_url = Some(format!("{base}/as-metadata"));

    let error = match begin_authorization(&mut provider, &client).await {
        Err(error) => error,
        Ok(_) => panic!("a document without an issuer is refused"),
    };
    assert_eq!(failure_kind(&error), Some(OAuthFailureKind::NeedsAuth));
    assert!(
        error
            .to_string()
            .contains("not a valid authorization server metadata"),
        "{error}"
    );
    task.abort();
}

/// senpi#7875 (review MEDIUM 4): the transports record the challenge under the key discovery reads. The modern POST
/// path receives a 401 naming its metadata URL, and the sign-in that follows reads exactly that URL — a key or
/// normalization mismatch would silently fall back to the well-known path here.
#[tokio::test]
async fn a_401_on_the_modern_transport_names_the_metadata_the_next_sign_in_reads() {
    use maho_ext_mcp::{
        modern::{
            era::{ProbeHttpRequest, ProbeHttpResponse},
            http_fetch::modern_http_fetch,
        },
        transport_sdk::McpTransportSpec,
    };
    use std::collections::BTreeMap;
    let server = challenged_server().await;
    let url = format!("{}/mcp", server.base);
    let spec = McpTransportSpec::Http {
        url: url.parse().expect("test fixture"),
        headers: BTreeMap::new(),
    };
    let request = ProbeHttpRequest {
        body: r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#.into(),
        headers: BTreeMap::new(),
    };
    let response = modern_http_fetch(&spec, None, request, Duration::from_secs(5), false)
        .await
        .unwrap_or_else(|error| panic!("a 401 is a response, not a transport failure: {error:?}"));
    assert_eq!(response.status, 401);
    // The server answered only with the URL the next sign-in must read.
    assert_eq!(
        maho_ext_mcp::auth::oauth::challenge_resource_metadata(&url),
        Some(server.metadata_url()),
        "the transport records under the key discovery reads"
    );

    let root = tempfile::tempdir().expect("test fixture");
    let client = reqwest::Client::new();
    let mut provider = provider(root.path(), "modern-401", &url);
    provider.scopes = None;
    begin_authorization(&mut provider, &client)
        .await
        .expect("the sign-in reads the challenged metadata");
    assert!(
        server.hits().contains(&"custom".to_owned()),
        "the sign-in read the URL the 401 named: {:?}",
        server.hits()
    );
}

/// senpi#7875 (review MEDIUM 4): the legacy HTTP invocation records the 401's metadata URL under the key discovery
/// reads, so the sign-in that follows reads exactly what the server named.
#[tokio::test]
async fn a_401_on_the_legacy_transport_names_the_metadata_the_next_sign_in_reads() {
    use maho_ext_mcp::{
        log::McpLogger,
        transport_sdk::{McpClient, McpTransportSpec},
    };
    let server = challenged_server().await;
    let url = format!("{}/mcp", server.base);
    let root = tempfile::tempdir().expect("test fixture");
    let logger = Arc::new(Mutex::new(
        McpLogger::new("legacy-401", root.path(), None).expect("test fixture"),
    ));
    let spec = McpTransportSpec::Http {
        url: url.parse().expect("test fixture"),
        headers: Default::default(),
    };
    let client = McpClient::materialize("legacy-401", &spec, logger)
        .await
        .expect("test fixture");
    let failure = client
        .request("tools/list", json!({}), Duration::from_secs(5))
        .await
        .expect_err("a 401 is a failure");
    assert_eq!(
        failure.kind,
        maho_ext_mcp::errors::McpErrorKind::Auth,
        "{failure}"
    );
    assert_eq!(
        maho_ext_mcp::auth::oauth::challenge_resource_metadata(&url),
        Some(server.metadata_url()),
        "the legacy transport records under the key discovery reads"
    );

    let mut provider = provider(root.path(), "legacy-401-flow", &url);
    provider.scopes = None;
    begin_authorization(&mut provider, &reqwest::Client::new())
        .await
        .expect("the sign-in reads the challenged metadata");
    assert!(
        server.hits().contains(&"custom".to_owned()),
        "the sign-in read the URL the 401 named: {:?}",
        server.hits()
    );
}

/// senpi#7875 (review MEDIUM 1): a challenged URL whose host refuses the connection is a transport failure, so the
/// sign-in still discovers the well-known path, and the unreachable recording is forgotten.
#[tokio::test]
async fn an_unreachable_challenge_url_falls_back_and_is_forgotten() {
    let server = challenged_server().await;
    let root = tempfile::tempdir().expect("test fixture");
    let client = reqwest::Client::new();
    let server_url = format!("{}/mcp", server.base);
    let mut provider = provider(root.path(), "unreachable", &server_url);
    provider.scopes = None;
    // A loopback port nothing listens on: connecting is refused instead of answering a status.
    let dead = std::net::TcpListener::bind("127.0.0.1:0").expect("test fixture");
    let dead_port = dead.local_addr().expect("test fixture").port();
    drop(dead);
    maho_ext_mcp::auth::oauth::record_challenge_resource_metadata(
        &server_url,
        Some(&format!("http://127.0.0.1:{dead_port}/resource-metadata")),
    );

    let begin = begin_authorization(&mut provider, &client)
        .await
        .expect("a refused challenge URL does not fail the sign-in");
    let authorization = begin.authorization_url.expect("test fixture");
    assert_eq!(server.hits(), ["well-known"]);
    assert_eq!(
        authorization
            .query_pairs()
            .find(|(key, _)| key == "resource")
            .map(|(_, value)| value.into_owned()),
        Some(format!("{}/mcp", server.base))
    );
    assert_eq!(
        maho_ext_mcp::auth::oauth::challenge_resource_metadata(&server_url),
        None,
        "an unreachable recording is dropped so it cannot break a later sign-in"
    );
}

/// senpi#7875 (review MEDIUM 2): a challenge naming a plaintext URL off loopback is not trusted, so the sign-in reads
/// the well-known path instead of fetching metadata over cleartext.
#[tokio::test]
async fn a_cleartext_challenge_url_off_loopback_is_ignored() {
    let server = challenged_server().await;
    let root = tempfile::tempdir().expect("test fixture");
    let client = reqwest::Client::new();
    let server_url = format!("{}/mcp", server.base);
    let mut provider = provider(root.path(), "cleartext-challenge", &server_url);
    provider.scopes = None;
    let challenge =
        r#"Bearer error="invalid_token", resource_metadata="http://metadata.example.test/prm""#;
    maho_ext_mcp::auth::oauth::record_challenge(&server_url, Some(challenge));
    assert_eq!(
        maho_ext_mcp::auth::oauth::challenge_resource_metadata(&server_url),
        None,
        "a cleartext challenge URL is not recorded"
    );

    let begin = begin_authorization(&mut provider, &client)
        .await
        .expect("test fixture");
    let authorization = begin.authorization_url.expect("test fixture");
    assert_eq!(server.hits(), ["well-known"]);
    assert_eq!(
        authorization
            .query_pairs()
            .find(|(key, _)| key == "resource")
            .map(|(_, value)| value.into_owned()),
        Some(format!("{}/mcp", server.base))
    );
}

/// senpi#7875 (review LOW 5): `checkResourceAllowed` is one-directional — the server's path must start with the
/// metadata's path. A metadata resource naming a deeper path than the server is refused, even on the same origin.
#[tokio::test]
async fn metadata_naming_a_deeper_path_than_the_server_is_refused() {
    let fixture = fixture_with_named_resource(|base| Some(format!("{base}/mcp/sub"))).await;
    let root = tempfile::tempdir().expect("test fixture");
    let mut provider = provider(root.path(), "deeper", &format!("{}/mcp", fixture.base));
    let client = reqwest::Client::new();
    let error = match begin_authorization(&mut provider, &client).await {
        Err(error) => error,
        Ok(_) => panic!("a deeper metadata path must be refused"),
    };
    assert_eq!(
        failure_kind(&error),
        Some(OAuthFailureKind::ResourceMismatch)
    );
    assert!(
        error
            .to_string()
            .contains(&format!("{}/mcp/sub", fixture.base)),
        "{error}"
    );
}

/// senpi#7875 (review LOW 5): the metadata's path may be a prefix of the server's, so a parent resource is allowed.
#[tokio::test]
async fn metadata_naming_a_parent_path_of_the_server_is_sent_verbatim() {
    let fixture = fixture_with_named_resource(|base| Some(base.to_owned())).await;
    let root = tempfile::tempdir().expect("test fixture");
    let client = reqwest::Client::new();
    let mut provider = provider(root.path(), "parent", &format!("{}/mcp", fixture.base));
    let begin = begin_authorization(&mut provider, &client)
        .await
        .expect("test fixture");
    let authorization = begin.authorization_url.expect("test fixture");
    assert_eq!(
        authorization
            .query_pairs()
            .find(|(key, _)| key == "resource")
            .map(|(_, value)| value.into_owned()),
        Some(fixture.base.clone())
    );
}

/// senpi#7875 (review LOW 6): the code exchange sends the resource the authorization request carried, recorded with
/// the sign-in's verifier, even when the metadata's document changes in between.
#[tokio::test]
async fn the_exchange_sends_the_resource_the_authorization_request_carried() {
    let mut fixture = fixture_with(Some(Named::Origin)).await;
    let root = tempfile::tempdir().expect("test fixture");
    let client = reqwest::Client::new();
    let mut provider = provider(
        root.path(),
        "flow-resource",
        &format!("{}/mcp", fixture.base),
    );
    let begin = begin_authorization(&mut provider, &client)
        .await
        .expect("test fixture");
    let authorization = begin.authorization_url.expect("test fixture");
    let sent_at_begin = authorization
        .query_pairs()
        .find(|(key, _)| key == "resource")
        .map(|(_, value)| value.into_owned())
        .expect("test fixture");
    assert_eq!(sent_at_begin, fixture.base);

    // The protected-resource document now names nothing: the exchange still sends the approved resource.
    *fixture.named.lock().expect("test fixture") = None;
    finish_authorization(&provider, "fixture-code", Some(&fixture.base), &client)
        .await
        .expect("the exchange succeeds");
    let form = next_form(&mut fixture).await;
    assert!(form.contains(&("grant_type".into(), "authorization_code".into())));
    assert_eq!(resources(&form), [sent_at_begin.as_str()]);
}

/// senpi#7875 (review LOW 9): client-credentials requests carry the metadata's `resource` verbatim and the configured
/// scopes only, never the metadata's `scopes_supported`.
#[tokio::test]
async fn client_credentials_sends_the_metadata_resource_and_configured_scopes_only() {
    let mut fixture = fixture_with(Some(Named::Origin)).await;
    let root = tempfile::tempdir().expect("test fixture");
    let client = reqwest::Client::new();
    let mut provider = provider(root.path(), "cred-grant", &format!("{}/mcp", fixture.base));
    provider.scopes = Some(vec!["configured:only".into()]);
    fixture
        .scopes
        .lock()
        .expect("test fixture")
        .replace(vec!["meta:one".into(), "meta:two".into()]);
    client_credentials_grant(&mut provider, &client)
        .await
        .expect("test fixture");
    let form = next_form(&mut fixture).await;
    assert!(form.contains(&("grant_type".into(), "client_credentials".into())));
    assert_eq!(
        form.iter()
            .find(|(key, _)| key == "scope")
            .map(|(_, value)| value.clone()),
        Some("configured:only".to_owned())
    );
    // `Named::Origin` names the server's origin, which is sent byte for byte.
    assert_eq!(resources(&form), [fixture.base.as_str()]);
}
