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
    /// The `resource` the protected resource metadata names, if the server publishes any.
    resource: Option<String>,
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
    let Some(resource) = &state.resource else {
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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test fixture");
    let base = format!("http://{}", listener.local_addr().expect("test fixture"));
    let (forms, receiver) = unbounded_channel();
    let hits: Arc<Mutex<Vec<String>>> = Arc::default();
    let resource = named.map(|named| match named {
        Named::Origin => base.clone(),
        Named::Exact(resource) => resource.to_owned(),
    });
    let scopes: Arc<Mutex<Option<Vec<String>>>> = Arc::default();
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
            resource,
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
    let app = axum::Router::new()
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
