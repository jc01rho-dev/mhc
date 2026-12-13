use maho_ext_mcp::auth::oauth::{OAuthServerInfo, request_tokens};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, time::Duration};

#[tokio::test]
async fn token_endpoint_authentication_matches_server_metadata_and_registration() {
    use axum::{Form, Json, Router, http::HeaderMap, routing::post};
    let (sender, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let handler = post(
        move |headers: HeaderMap, Form(form): Form<BTreeMap<String, String>>| {
            let sender = sender.clone();
            async move {
                sender
                    .send((
                        headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_owned),
                        form,
                    ))
                    .unwrap();
                Json(json!({"access_token":"fixture-access","token_type":"Bearer"}))
            }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/token", handler))
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let client = reqwest::Client::new();
    for (methods, hint, expected) in [
        (None, None, "basic"),
        (Some(vec!["client_secret_post"]), None, "post"),
        (Some(vec!["none"]), None, "none"),
        (
            Some(vec!["client_secret_basic", "client_secret_post"]),
            Some("client_secret_post"),
            "post",
        ),
    ] {
        let mut metadata = json!({"token_endpoint":format!("http://{address}/token")});
        if let Some(methods) = methods {
            metadata["token_endpoint_auth_methods_supported"] = json!(methods);
        }
        let info = OAuthServerInfo {
            authorization_server_url: format!("http://{address}"),
            authorization_server_metadata: metadata,
            resource_metadata: Value::Null,
        };
        let mut registration = json!({"client_id":"client","client_secret":"secret"});
        if let Some(hint) = hint {
            registration["token_endpoint_auth_method"] = json!(hint);
        }
        request_tokens(
            &client,
            &info,
            &registration,
            vec![("grant_type".into(), "client_credentials".into())],
        )
        .await
        .unwrap();
        let (authorization, form) = tokio::time::timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        match expected {
            "basic" => {
                assert_eq!(authorization.as_deref(), Some("Basic Y2xpZW50OnNlY3JldA=="));
                assert!(!form.contains_key("client_secret"));
                assert!(!form.contains_key("client_id"));
            }
            "post" => {
                assert!(authorization.is_none());
                assert_eq!(form["client_id"], "client");
                assert_eq!(form["client_secret"], "secret");
            }
            _ => {
                assert!(authorization.is_none());
                assert_eq!(form["client_id"], "client");
                assert!(!form.contains_key("client_secret"));
            }
        }
    }
    drop(client);
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}
#[tokio::test]
async fn discovery_falls_back_to_origin_without_resource_metadata() {
    use axum::{Json, Router, routing::get};
    use maho_ext_mcp::auth::{
        oauth::discover, oauth_provider::McpOAuthProvider, token_store::McpTokenStore,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let metadata = json!({"issuer":format!("http://{address}"),"authorization_endpoint":format!("http://{address}/authorize"),"token_endpoint":format!("http://{address}/token"),"response_types_supported":["code"]});
    let expected = metadata.clone();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route(
                "/.well-known/oauth-authorization-server",
                get(move || {
                    let metadata = metadata.clone();
                    async move { Json(metadata) }
                }),
            ),
        )
        .with_graceful_shutdown(async {
            let _ = stopped.await;
        })
        .await
        .unwrap();
    });
    let root = tempfile::tempdir().unwrap();
    let mut provider = McpOAuthProvider::new(McpTokenStore::new(
        root.path(),
        "fallback",
        &format!("http://{address}/mcp"),
    ));
    provider.require_https = false;
    let client = reqwest::Client::new();
    let info = discover(&provider, &client).await.unwrap();
    assert_eq!(info.authorization_server_url, format!("http://{address}/"));
    assert_eq!(info.authorization_server_metadata, expected);
    assert!(info.resource_metadata.is_null());
    drop(client);
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

// oauth-client-secret.test.ts (audit D-08): a configured client authenticates with its secret instead of a stored
// registration, and a server that accepts no secret form refuses it.
#[test]
fn a_configured_client_secret_wins_over_the_stored_registration() {
    let root = tempfile::tempdir().unwrap();
    let mut provider = maho_ext_mcp::auth::oauth_provider::McpOAuthProvider::new(
        maho_ext_mcp::auth::token_store::McpTokenStore::new(root.path(), "fix", "https://mcp.test"),
    );
    provider.server_name = "fix".into();
    provider.client_id = Some("cc-client".into());
    provider.client_secret = Some("s3cret".into());
    let info = provider
        .client_information_for_metadata(Some(&json!(
            {"token_endpoint_auth_methods_supported": ["client_secret_basic"]}
        )))
        .unwrap()
        .expect("the configured client");
    assert_eq!(info["client_id"], "cc-client");
    assert_eq!(info["client_secret"], "s3cret");
    let error = provider
        .client_information_for_metadata(Some(&json!(
            {"token_endpoint_auth_methods_supported": ["private_key_jwt"]}
        )))
        .expect_err("no secret form is supported");
    assert!(error.terminal);
}

// oauth-client-registration.test.ts (audit D-07): the metadata document is used only where the server advertises
// support, `cimd` refuses a server without it, and a configured clientId wins over a supported document.
#[test]
fn client_selection_follows_the_advertised_support() {
    use maho_ext_mcp::config_schema::ClientRegistration;
    let root = tempfile::tempdir().unwrap();
    let mut provider = maho_ext_mcp::auth::oauth_provider::McpOAuthProvider::new(
        maho_ext_mcp::auth::token_store::McpTokenStore::new(root.path(), "fix", "https://mcp.test"),
    );
    provider.server_name = "fix".into();
    provider.client_metadata_url = Some("https://client.example/doc.json".into());
    let supporting = json!({"client_id_metadata_document_supported": true});
    assert_eq!(
        provider
            .configured_client_information(Some(&supporting))
            .unwrap()
            .expect("the document")["client_id"],
        "https://client.example/doc.json"
    );
    assert_eq!(
        provider
            .configured_client_information(Some(&json!({})))
            .unwrap(),
        None
    );
    provider.client_registration = Some(ClientRegistration::Cimd);
    let error = provider
        .configured_client_information(Some(&json!({})))
        .expect_err("cimd refuses a server without document support");
    assert!(error.terminal);
    provider.client_id = Some("configured".into());
    provider.client_registration = None;
    assert_eq!(
        provider
            .configured_client_information(Some(&supporting))
            .unwrap()
            .expect("the configured client")["client_id"],
        "configured"
    );
}

// oauth-client-registration.test.ts (D-07): a dynamic registration sends `oauth.clientName` as `client_name`.
#[test]
fn a_dynamic_registration_sends_the_configured_client_name() {
    let root = tempfile::tempdir().unwrap();
    let mut provider = maho_ext_mcp::auth::oauth_provider::McpOAuthProvider::new(
        maho_ext_mcp::auth::token_store::McpTokenStore::new(root.path(), "fix", "https://mcp.test"),
    );
    provider.client_name = Some("my client".into());
    assert_eq!(provider.client_metadata()["client_name"], "my client");
}

// Review MEDIUM (c): the token exchange itself carries the secret. A configured
// client+secret must reach the token endpoint as HTTP Basic (method advertised) or as
// form `client_secret` (post advertised), never dropped by the selection layer.
#[tokio::test]
async fn token_exchange_sends_the_configured_secret() {
    use axum::{Form, Json, Router, http::HeaderMap, routing::post};
    let (sender, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let handler = post(
        move |headers: HeaderMap, Form(form): Form<BTreeMap<String, String>>| {
            let sender = sender.clone();
            async move {
                sender
                    .send((
                        headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_owned),
                        form,
                    ))
                    .unwrap();
                Json(json!({"access_token":"fixture-access","token_type":"Bearer"}))
            }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/token", handler))
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let root = tempfile::tempdir().unwrap();
    let mut provider = maho_ext_mcp::auth::oauth_provider::McpOAuthProvider::new(
        maho_ext_mcp::auth::token_store::McpTokenStore::new(
            root.path(),
            "fix",
            &format!("http://{address}/mcp"),
        ),
    );
    provider.require_https = false;
    provider.server_name = "fix".into();
    provider.client_id = Some("cc-client".into());
    provider.client_secret = Some("s3cret".into());
    let client = reqwest::Client::new();
    for (advertised, expect_basic) in [("client_secret_basic", true), ("client_secret_post", false)]
    {
        let metadata = json!({
            "token_endpoint": format!("http://{address}/token"),
            "token_endpoint_auth_methods_supported": [advertised],
        });
        let registration = provider
            .client_information_for_metadata(Some(&metadata))
            .unwrap()
            .expect("the configured client");
        let info = OAuthServerInfo {
            authorization_server_url: format!("http://{address}"),
            authorization_server_metadata: metadata,
            resource_metadata: Value::Null,
        };
        request_tokens(
            &client,
            &info,
            &registration,
            vec![("grant_type".into(), "client_credentials".into())],
        )
        .await
        .unwrap();
        let (authorization, form) =
            tokio::time::timeout(std::time::Duration::from_secs(2), requests.recv())
                .await
                .unwrap()
                .unwrap();
        if expect_basic {
            assert_eq!(
                authorization.as_deref(),
                Some("Basic Y2MtY2xpZW50OnMzY3JldA==")
            );
            assert!(!form.contains_key("client_secret"));
        } else {
            assert!(authorization.is_none());
            assert_eq!(form["client_id"], "cc-client");
            assert_eq!(form["client_secret"], "s3cret");
        }
    }
    drop(client);
    stop.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

/// A loopback authorization server for the client-selection flow: root metadata (no protected resource
/// metadata, so discovery falls back to the origin), and a registration endpoint that counts its hits.
struct MockAuthorizationServer {
    address: std::net::SocketAddr,
    registrations: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    stop: tokio::sync::oneshot::Sender<()>,
    server: tokio::task::JoinHandle<()>,
}
impl MockAuthorizationServer {
    fn resource(&self) -> String {
        format!("http://{}/mcp", self.address)
    }
    fn registrations(&self) -> usize {
        self.registrations.load(std::sync::atomic::Ordering::SeqCst)
    }
    async fn shutdown(self) {
        let _ = self.stop.send(());
        tokio::time::timeout(Duration::from_secs(2), self.server)
            .await
            .expect("the mock authorization server stops")
            .expect("the mock authorization server task");
    }
}
async fn mock_authorization_server(document_supported: bool) -> MockAuthorizationServer {
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the mock authorization server");
    let address = listener
        .local_addr()
        .expect("mock authorization server address");
    let base = format!("http://{address}");
    let metadata = json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "registration_endpoint": format!("{base}/register"),
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"],
        "client_id_metadata_document_supported": document_supported,
    });
    let registrations = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = registrations.clone();
    let app = Router::new()
        .route(
            "/.well-known/oauth-authorization-server",
            get(move || {
                let metadata = metadata.clone();
                async move { Json(metadata) }
            }),
        )
        .route(
            "/register",
            post(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Json(json!({"client_id": "registered", "token_endpoint_auth_method": "none"}))
                }
            }),
        )
        // A loopback flow ends by redeeming its code, so the fixture's token endpoint answers tokens.
        .route(
            "/token",
            post(|| async {
                Json(json!({"access_token": "fixture-access", "refresh_token": "fixture-refresh", "token_type": "Bearer"}))
            }),
        );
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .expect("serve the mock authorization server");
    });
    MockAuthorizationServer {
        address,
        registrations,
        stop,
        server,
    }
}
fn flow_provider(
    root: &Path,
    name: &str,
    server: &MockAuthorizationServer,
) -> maho_ext_mcp::auth::oauth_provider::McpOAuthProvider {
    let mut provider = maho_ext_mcp::auth::oauth_provider::McpOAuthProvider::new(
        maho_ext_mcp::auth::token_store::McpTokenStore::new(root, name, &server.resource()),
    );
    provider.require_https = false;
    provider.server_name = name.into();
    provider
}
fn authorization_param(begin: &maho_ext_mcp::auth::oauth::BeginAuthResult, key: &str) -> String {
    begin
        .authorization_url
        .as_ref()
        .expect("an authorization URL")
        .query_pairs()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default()
}

// Review HIGH: the real authorization flow selects the client from the discovered metadata. A server that
// advertises metadata documents gets the configured document URL as client_id without a registration; `dcr`
// registers anyway; without discovered metadata the document URL is still the client id.
#[tokio::test]
async fn the_authorization_flow_selects_the_client_from_discovered_metadata() {
    use maho_ext_mcp::{auth::oauth::begin_authorization, config_schema::ClientRegistration};
    let server = mock_authorization_server(true).await;
    let root = tempfile::tempdir().unwrap();
    let client = reqwest::Client::new();
    let document = "https://client.example/doc.json";
    let mut provider = flow_provider(root.path(), "cimd", &server);
    provider.client_metadata_url = Some(document.into());
    assert_eq!(
        provider
            .configured_client_information(None)
            .unwrap()
            .expect("the document without metadata")["client_id"],
        document
    );
    let begin = begin_authorization(&mut provider, &client).await.unwrap();
    assert_eq!(authorization_param(&begin, "client_id"), document);
    assert_eq!(server.registrations(), 0);
    let mut forced = flow_provider(root.path(), "dcr", &server);
    forced.client_metadata_url = Some(document.into());
    forced.client_registration = Some(ClientRegistration::Dcr);
    let begin = begin_authorization(&mut forced, &client).await.unwrap();
    assert_eq!(authorization_param(&begin, "client_id"), "registered");
    assert_eq!(server.registrations(), 1);
    drop(client);
    server.shutdown().await;
}

// Review HIGH/LOW: against a server without metadata-document support, `cimd` refuses before any
// registration, `auto` falls back to dynamic registration, and `cimd` without a document URL is refused.
#[tokio::test]
async fn cimd_is_refused_where_the_server_has_no_document_support() {
    use maho_ext_mcp::{
        auth::oauth::{OAuthRequestError, begin_authorization},
        config_schema::ClientRegistration,
    };
    let server = mock_authorization_server(false).await;
    let root = tempfile::tempdir().unwrap();
    let client = reqwest::Client::new();
    let mut strict = flow_provider(root.path(), "strict", &server);
    strict.client_metadata_url = Some("https://client.example/doc.json".into());
    strict.client_registration = Some(ClientRegistration::Cimd);
    let Err(error) = begin_authorization(&mut strict, &client).await else {
        panic!("cimd refuses a server without document support");
    };
    assert!(matches!(&error, OAuthRequestError::Flow(flow) if flow.terminal));
    assert_eq!(server.registrations(), 0);
    let mut automatic = flow_provider(root.path(), "auto", &server);
    automatic.client_metadata_url = Some("https://client.example/doc.json".into());
    let begin = begin_authorization(&mut automatic, &client).await.unwrap();
    assert_eq!(authorization_param(&begin, "client_id"), "registered");
    assert_eq!(server.registrations(), 1);
    let mut documentless = flow_provider(root.path(), "documentless", &server);
    documentless.client_registration = Some(ClientRegistration::Cimd);
    assert!(
        documentless
            .configured_client_information(None)
            .expect_err("cimd needs a document URL")
            .terminal
    );
    drop(client);
    server.shutdown().await;
}

// Review MEDIUM (b): a stored dynamic registration keeps every field it was saved with; a configured secret
// replaces only its secret.
#[test]
fn a_stored_registration_keeps_its_fields_and_takes_the_configured_secret() {
    let root = tempfile::tempdir().unwrap();
    let mut provider = maho_ext_mcp::auth::oauth_provider::McpOAuthProvider::new(
        maho_ext_mcp::auth::token_store::McpTokenStore::new(root.path(), "fix", "https://mcp.test"),
    );
    provider
        .save_client_information(
            json!({"client_id": "dyn", "client_secret": "stored", "token_endpoint_auth_method": "client_secret_post"}),
            Some("https://as.example"),
        )
        .unwrap();
    let metadata = json!({});
    let stored = provider
        .client_information_for_metadata(Some(&metadata))
        .unwrap()
        .expect("the stored registration");
    assert_eq!(stored["client_id"], "dyn");
    assert_eq!(stored["client_secret"], "stored");
    assert_eq!(stored["token_endpoint_auth_method"], "client_secret_post");
    provider.client_secret = Some("configured".into());
    let merged = provider
        .client_information_for_metadata(Some(&metadata))
        .unwrap()
        .expect("the stored registration");
    assert_eq!(merged["client_id"], "dyn");
    assert_eq!(merged["client_secret"], "configured");
    assert_eq!(merged["token_endpoint_auth_method"], "client_secret_post");
}

fn free_loopback_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

// Review MEDIUM (a): `oauth.callbackUrl` is the redirect URI of `build_provider`, and the loopback flow listens
// exactly there.
#[tokio::test]
async fn a_per_server_callback_url_is_the_redirect_and_the_listener() {
    let port = free_loopback_port();
    assert_callback_url_is_the_redirect_and_the_listener(
        format!("http://127.0.0.1:{port}/oauth/cb"),
        None,
    )
    .await;
}

// A root-path `oauth.callbackUrl` keeps its `/` path instead of falling back to `/callback`.
#[tokio::test]
async fn a_root_path_callback_url_is_the_redirect_and_the_listener() {
    let port = free_loopback_port();
    assert_callback_url_is_the_redirect_and_the_listener(format!("http://127.0.0.1:{port}/"), None)
        .await;
}

// The port of `oauth.callbackUrl` wins over a caller port (`oauth.callbackPort`), which only fills an unset one.
#[tokio::test]
async fn the_callback_url_port_wins_over_a_caller_port() {
    let port = free_loopback_port();
    let other = free_loopback_port();
    assert_callback_url_is_the_redirect_and_the_listener(
        format!("http://127.0.0.1:{port}/oauth/cb"),
        Some(other),
    )
    .await;
}

async fn assert_callback_url_is_the_redirect_and_the_listener(
    callback: String,
    caller_port: Option<u16>,
) {
    use maho_ext_mcp::{
        auth::commands_auth::{build_provider, run_loopback_auth},
        config_schema::{McpServerConfig, OAuthConfig, Transport},
    };
    let server = mock_authorization_server(true).await;
    let config = McpServerConfig {
        transport: Some(Transport::Http),
        url: Some(server.resource()),
        oauth: Some(OAuthConfig {
            callback_url: Some(callback.clone()),
            client_metadata_url: Some("https://client.example/doc.json".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let root = tempfile::tempdir().unwrap();
    let mut provider = build_provider(
        "callback",
        &config,
        root.path(),
        Some("http://127.0.0.1:0/callback"),
    )
    .unwrap();
    assert_eq!(provider.redirect_url.as_deref(), Some(callback.as_str()));
    provider.require_https = false;
    let client = reqwest::Client::new();
    let probe = client.clone();
    let expected = callback.clone();
    let result = run_loopback_auth(provider, caller_port, &client, |authorization| async move {
        let redirect = authorization
            .query_pairs()
            .find(|(name, _)| name == "redirect_uri")
            .map(|(_, value)| value.into_owned());
        assert_eq!(redirect.as_deref(), Some(expected.as_str()));
        let status = probe
            .get(format!("{expected}?code=fixture&state=forged"))
            .send()
            .await
            .unwrap()
            .status();
        // senpi#7859: an answer for another sign-in is discarded with a 400, and this sign-in keeps waiting for its
        // own answer instead of failing on the stranger's.
        assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
        // The test then completes the loopback flow by handing back the authorization response this sign-in's
        // redirect names (loopback_auth() itself redeems it once the callback listener sees the answer, senpi#7859).
        let state = authorization
            .query_pairs()
            .find(|(name, _)| name == "state")
            .map(|(_, value)| value.into_owned())
            .expect("the authorization URL carries a state");
        let status = probe
            .get(format!("{expected}?code=fixture&state={state}"))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, reqwest::StatusCode::OK);
        Ok(())
    })
    .await;
    // senpi#7859: the foreign answer was discarded and this sign-in's own answer completed the flow, so the code was
    // redeemed at the token endpoint the fixture names.
    assert!(
        result.is_ok(),
        "the sign-in's own answer completes the flow: {result:?}"
    );
    drop(client);
    server.shutdown().await;
}
