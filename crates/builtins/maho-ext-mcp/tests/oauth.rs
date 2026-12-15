use maho_ext_mcp::auth::{
    oauth::*, oauth_errors::OAuthFailureKind, oauth_provider::*, oauth_refresh::*,
    token_store::McpStoredAuth,
};
use serde_json::json;
#[test]
fn expiry_leeway_includes_exact_boundary() {
    // A record with no measurable lifetime (no obtainedAt) gets the unknown-lifetime leeway (senpi#7859).
    let mut record = McpStoredAuth {
        access_token: Some("fixture".into()),
        expires_at: Some(30000.0),
        ..Default::default()
    };
    assert!(is_token_stale(Some(&record), 0.0));
    record.expires_at = Some(30001.0);
    assert!(!is_token_stale(Some(&record), 0.0));
    record.expires_at = None;
    assert!(!is_token_stale(Some(&record), 0.0));
    record.access_token = None;
    assert!(is_token_stale(Some(&record), 0.0));
}
/// senpi#7859 (oauth-refresh-leeway.test.ts): the leeway is a tenth of the token's lifetime, at most a minute, so a
/// short-lived token is used as is until shortly before its expiry instead of being refreshed right after issue.
#[test]
fn refresh_leeway_follows_the_token_lifetime() {
    let record = |lifetime_ms: f64| McpStoredAuth {
        access_token: Some("fixture".into()),
        expires_at: Some(lifetime_ms),
        obtained_at: Some(0.0),
        ..Default::default()
    };
    // 300 s token: 30 s leeway, fresh at 0/260 s, stale from 270 s on.
    let five_minutes = record(300_000.0);
    for at in [0.0, 200_000.0, 269_999.0] {
        assert!(!is_token_stale(Some(&five_minutes), at), "fresh at {at}");
    }
    assert!(is_token_stale(Some(&five_minutes), 270_000.0));
    assert_eq!(refresh_leeway_ms(&five_minutes), 30_000.0);
    // 20 s token: 2 s leeway, fresh at 0/17 s, stale from 18 s on.
    let short = record(20_000.0);
    assert!(!is_token_stale(Some(&short), 0.0));
    assert!(!is_token_stale(Some(&short), 17_000.0));
    assert!(is_token_stale(Some(&short), 18_000.0));
    assert_eq!(refresh_leeway_ms(&short), 2_000.0);
    // 1 h token: a tenth is 6 min, capped at one minute.
    let hour = record(3_600_000.0);
    assert!(!is_token_stale(Some(&hour), 3_539_999.0));
    assert!(is_token_stale(Some(&hour), 3_540_000.0));
    assert_eq!(refresh_leeway_ms(&hour), MAX_REFRESH_LEEWAY_MS);
    // A record from before obtainedAt was stored: 30 s.
    assert_eq!(
        refresh_leeway_ms(&McpStoredAuth {
            expires_at: Some(300_000.0),
            ..Default::default()
        }),
        UNKNOWN_LIFETIME_LEEWAY_MS
    );
}
/// A saved token response records when it arrived, so the lifetime the leeway derives from survives the store.
#[test]
fn saving_a_token_response_records_when_it_was_obtained() {
    let tokens = OAuthTokens {
        access_token: "a".into(),
        refresh_token: None,
        token_type: "Bearer".into(),
        expires_in: Some(1_000.0),
    };
    let record = merge_tokens_into_stored_auth(None, &tokens, "https://x.test/mcp", 5_000.0, None);
    assert_eq!(record.expires_at, Some(1_005_000.0));
    assert_eq!(record.obtained_at, Some(5_000.0));
    // A response without expires_in leaves the previous lifetime record alone rather than inventing one.
    let timeless = OAuthTokens {
        expires_in: None,
        ..tokens
    };
    let kept =
        merge_tokens_into_stored_auth(Some(record), &timeless, "https://x.test/mcp", 9_000.0, None);
    assert_eq!(kept.expires_at, None);
    assert_eq!(kept.obtained_at, None);
}
#[test]
fn proof_key_support_must_be_explicit() {
    assert!(
        assert_s256_supported(
            Some(&json!({"code_challenge_methods_supported":["S256"]})),
            "srv"
        )
        .is_ok()
    );
    for metadata in [
        json!({}),
        json!({"code_challenge_methods_supported":["plain"]}),
    ] {
        assert_eq!(
            assert_s256_supported(Some(&metadata), "srv")
                .unwrap_err()
                .oauth_kind,
            OAuthFailureKind::S256Unsupported
        );
    }
}
#[test]
fn authorization_denied_names_the_server_reason() {
    let OAuthRequestError::Flow(error) =
        authorization_denied("srv", "access_denied", Some("the user refused"))
    else {
        panic!("expected a flow error");
    };
    assert_eq!(error.oauth_kind, OAuthFailureKind::AuthorizationDenied);
    assert!(error.terminal);
    assert_eq!(error.oauth_error.as_deref(), Some("access_denied"));
    assert_eq!(
        error.oauth_error_description.as_deref(),
        Some("the user refused")
    );
    assert!(error.error.message.contains("access_denied"));
    assert!(error.error.message.contains("the user refused"));
}
/// senpi#7859: an answer carrying another state never reaches the token endpoint and never spends the pending state,
/// so the sign-in still completes with its own answer.
#[tokio::test]
async fn a_foreign_state_is_discarded_and_the_pending_sign_in_survives() {
    use maho_ext_mcp::auth::oauth_provider::McpOAuthProvider;
    let root = tempfile::tempdir().unwrap();
    let mut provider = McpOAuthProvider::new(maho_ext_mcp::auth::token_store::McpTokenStore::new(
        root.path(),
        "srv",
        "https://idp.invalid/mcp",
    ));
    let state = provider.state().unwrap();
    let client = reqwest::Client::new();
    let foreign = complete_authorization(
        &mut provider,
        "http://127.0.0.1/callback?code=stolen&state=not-mine",
        &client,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(foreign,OAuthRequestError::Flow(error) if error.oauth_kind==OAuthFailureKind::StateMismatch)
    );
    // The pending state survived: the sign-in's own answer still consumes it (the token endpoint then fails
    // discovery, which is a different refusal than a state mismatch).
    assert!(provider.consume_state(Some(&state)));
    assert!(!provider.consume_state(Some(&state)));
}

#[tokio::test]
async fn refresh_returns_fresh_tokens_without_discovery_or_registration() {
    use maho_ext_mcp::auth::{oauth_provider::McpOAuthProvider, token_store::McpTokenStore};
    let root = tempfile::tempdir().unwrap();
    let store = McpTokenStore::new(root.path(), "fresh", "invalid discovery URL");
    store
        .write(McpStoredAuth {
            access_token: Some("fixture-fresh".into()),
            ..Default::default()
        })
        .unwrap();
    let manager = McpRefreshManager::new(
        std::sync::Arc::new(McpOAuthProvider::new(store)),
        reqwest::Client::new(),
    );
    assert_eq!(
        manager.refresh().await.unwrap().access_token,
        "fixture-fresh"
    );
}

#[tokio::test]
async fn missing_refresh_token_is_reported_before_discovery() {
    use maho_ext_mcp::auth::{oauth_provider::McpOAuthProvider, token_store::McpTokenStore};
    let root = tempfile::tempdir().unwrap();
    let store = McpTokenStore::new(root.path(), "missing", "invalid discovery URL");
    store
        .write(McpStoredAuth {
            access_token: Some("fixture-stale".into()),
            expires_at: Some(0.0),
            ..Default::default()
        })
        .unwrap();
    let manager = McpRefreshManager::new(
        std::sync::Arc::new(McpOAuthProvider::new(store)),
        reqwest::Client::new(),
    );
    assert!(
        matches!(manager.refresh().await,Err(OAuthRequestError::Flow(error)) if error.oauth_kind==OAuthFailureKind::NeedsAuth)
    );
}
#[tokio::test]
async fn a_refusal_that_is_not_transient_is_not_retried() {
    use maho_ext_mcp::auth::{oauth_provider::McpOAuthProvider, token_store::McpTokenStore};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let hits = Arc::new(AtomicUsize::new(0));
    let observed = hits.clone();
    let app = axum::Router::new().route(
        "/token",
        axum::routing::post(move || {
            let hits = observed.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    axum::Json(json!({"error":"invalid_request"})),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (shutdown, closed) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = closed.await;
            })
            .await
            .unwrap();
    });
    let root = tempfile::tempdir().unwrap();
    let store = McpTokenStore::new(root.path(), "nontransient", &base);
    store
        .write(McpStoredAuth {
            access_token: Some("fixture-stale".into()),
            refresh_token: Some("fixture-refresh".into()),
            expires_at: Some(0.0),
            issuer: Some(base.clone()),
            ..Default::default()
        })
        .unwrap();
    let mut provider = McpOAuthProvider::new(store.clone());
    provider.client_id = Some("fixture-client".into());
    let info = OAuthServerInfo {
        authorization_server_url: base.clone(),
        authorization_server_metadata: json!({"issuer":base.clone(),"token_endpoint":format!("{base}/token")}),
        resource_metadata: serde_json::Value::Null,
    };
    let mut manager = McpRefreshManager::new_with_options(
        Arc::new(provider),
        reqwest::Client::new(),
        RefreshManagerOptions {
            discover: Some(Arc::new(move |_| {
                let info = info.clone();
                Box::pin(async move { Ok(info) })
            })),
            ..Default::default()
        },
    );
    manager.retry_delay = std::time::Duration::ZERO;
    let result = manager.refresh().await;
    shutdown.send(()).unwrap();
    server.await.unwrap();
    // A status-only REFUSAL with an RFC 6749 code (`invalid_request`) needs a new sign-in and keeps the record; a
    // status-only answer with no OAuth body is handled by the timeout test below.
    assert!(
        matches!(result,Err(OAuthRequestError::Flow(error)) if error.oauth_kind==OAuthFailureKind::NeedsAuth)
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        store.read().unwrap().unwrap().refresh_token.as_deref(),
        Some("fixture-refresh")
    );
}
#[tokio::test]
async fn concurrent_failed_refreshes_share_one_request_and_later_calls_retry() {
    use maho_ext_mcp::auth::{oauth_provider::McpOAuthProvider, token_store::McpTokenStore};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let hits = Arc::new(AtomicUsize::new(0));
    let observed = hits.clone();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = release.clone();
    let (entered, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let app = axum::Router::new().route(
        "/token",
        axum::routing::post(move || {
            let hits = observed.clone();
            let gate = gate.clone();
            let entered = entered.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                entered.send(()).unwrap();
                gate.acquire().await.unwrap().forget();
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    axum::Json(json!({"error":"temporarily_unavailable"})),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (shutdown, closed) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = closed.await;
            })
            .await
            .unwrap();
    });
    let root = tempfile::tempdir().unwrap();
    let store = McpTokenStore::new(root.path(), "coalesce", &base);
    store
        .write(McpStoredAuth {
            access_token: Some("fixture-stale".into()),
            refresh_token: Some("fixture-refresh".into()),
            expires_at: Some(0.0),
            issuer: Some(base.clone()),
            ..Default::default()
        })
        .unwrap();
    let mut provider = McpOAuthProvider::new(store);
    provider.client_id = Some("fixture-client".into());
    let info = OAuthServerInfo {
        authorization_server_url: base.clone(),
        authorization_server_metadata: json!({"issuer":base.clone(),"token_endpoint":format!("{base}/token")}),
        resource_metadata: serde_json::Value::Null,
    };
    let manager = Arc::new(McpRefreshManager::new_with_options(
        Arc::new(provider),
        reqwest::Client::new(),
        RefreshManagerOptions {
            discover: Some(Arc::new(move |_| {
                let info = info.clone();
                Box::pin(async move { Ok(info) })
            })),
            // Exactly one request per refresh: the test is about coalescing, not about the retry loop.
            max_retries: Some(0),
            ..Default::default()
        },
    ));
    let mut first = Box::pin(manager.refresh());
    let mut second = Box::pin(manager.refresh());
    assert!(futures::poll!(&mut first).is_pending());
    tokio::time::timeout(std::time::Duration::from_secs(2), requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(futures::poll!(&mut second).is_pending());
    release.add_permits(2);
    let (first, second) = tokio::join!(first, second);
    let concurrent_hits = hits.load(Ordering::SeqCst);
    release.add_permits(1);
    let later = manager.refresh().await;
    shutdown.send(()).unwrap();
    server.await.unwrap();
    for result in [first, second, later] {
        // A temporary failure is retried on the next use and never asks for a new sign-in. Only the error half is
        // formatted on failure: `OAuthTokens` (the success half) has no `Debug`, so it must never be printed.
        let transient = match &result {
            Err(OAuthRequestError::Flow(error)) => error.oauth_kind == OAuthFailureKind::Transient,
            _ => false,
        };
        assert!(
            transient,
            "expected a transient failure, got {:?}",
            result.err()
        );
    }
    assert_eq!(concurrent_hits, 1);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}
#[tokio::test]
async fn injected_discover_replaces_sdk_discovery_on_the_cache_miss_path() {
    use maho_ext_mcp::auth::{
        oauth_errors::OAuthFlowError, oauth_provider::McpOAuthProvider, token_store::McpTokenStore,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let root = tempfile::tempdir().unwrap();
    let store = McpTokenStore::new(root.path(), "injected", "https://mcp.invalid/sse");
    store
        .write(McpStoredAuth {
            access_token: Some("stale".into()),
            refresh_token: Some("refresh".into()),
            expires_at: Some(0.0),
            ..Default::default()
        })
        .unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let observed = hits.clone();
    let discover: DiscoverFn = Arc::new(move |url| {
        let observed = observed.clone();
        let url = url.to_owned();
        Box::pin(async move {
            observed.fetch_add(1, Ordering::SeqCst);
            assert_eq!(url, "https://mcp.invalid/sse");
            Err(OAuthRequestError::Flow(Box::new(OAuthFlowError::new(
                OAuthFailureKind::NeedsAuth,
                "injected discovery",
            ))))
        })
    });
    let manager = McpRefreshManager::new_with_options(
        Arc::new(McpOAuthProvider::new(store)),
        reqwest::Client::new(),
        RefreshManagerOptions {
            discover: Some(discover),
            ..Default::default()
        },
    );
    let result = manager.refresh().await;
    assert!(
        matches!(&result,Err(OAuthRequestError::Flow(error)) if error.oauth_kind==OAuthFailureKind::NeedsAuth)
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "the injected discover must run on a cache miss"
    );
}
#[tokio::test]
async fn injected_discovery_overrides_stored_state_during_refresh() {
    use maho_ext_mcp::auth::{
        oauth_errors::OAuthFlowError, oauth_provider::McpOAuthProvider, token_store::McpTokenStore,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let root = tempfile::tempdir().unwrap();
    let store = McpTokenStore::new(root.path(), "cached", "https://mcp.invalid/sse");
    store
        .write(McpStoredAuth {
            access_token: Some("stale".into()),
            refresh_token: Some("refresh".into()),
            expires_at: Some(0.0),
            ..Default::default()
        })
        .unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let observed = hits.clone();
    let discover: DiscoverFn = Arc::new(move |_url| {
        let observed = observed.clone();
        Box::pin(async move {
            observed.fetch_add(1, Ordering::SeqCst);
            Err(OAuthRequestError::Flow(Box::new(OAuthFlowError::new(
                OAuthFailureKind::NeedsAuth,
                "must not run",
            ))))
        })
    });
    let manager = McpRefreshManager::new_with_options(
        Arc::new(McpOAuthProvider::new(store)),
        reqwest::Client::new(),
        RefreshManagerOptions {
            discover: Some(discover),
            ..Default::default()
        },
    );
    let result = manager.refresh().await;
    assert!(
        matches!(&result,Err(OAuthRequestError::Flow(error)) if error.oauth_kind==OAuthFailureKind::NeedsAuth)
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// senpi#7859 (`oauth-fetch-timeout.test.ts`): a token endpoint that never answers cannot hold the cross-process
/// token lock past the bound. The manager runs against a listener that accepts the connection and never replies, so a
/// missing bound would hang this test instead of passing it.
#[tokio::test]
async fn a_token_endpoint_that_never_answers_fails_transiently_within_the_bound() {
    use maho_ext_mcp::auth::{oauth_provider::McpOAuthProvider, token_store::McpTokenStore};
    use std::sync::Arc;
    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = hold.clone();
    let app = axum::Router::new().route(
        "/token",
        axum::routing::post(move || {
            let gate = gate.clone();
            async move {
                // Accepted, then never answered: the client's own bound must end the request.
                gate.acquire().await.unwrap().forget();
                (axum::http::StatusCode::OK, axum::Json(json!({})))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (shutdown, closed) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = closed.await;
            })
            .await
            .unwrap();
    });
    let root = tempfile::tempdir().unwrap();
    let store = McpTokenStore::new(root.path(), "silent", &base);
    store
        .write(McpStoredAuth {
            access_token: Some("fixture-stale".into()),
            refresh_token: Some("fixture-refresh".into()),
            expires_at: Some(0.0),
            issuer: Some(base.clone()),
            ..Default::default()
        })
        .unwrap();
    let mut provider = McpOAuthProvider::new(store.clone());
    provider.client_id = Some("fixture-client".into());
    let info = OAuthServerInfo {
        authorization_server_url: base.clone(),
        authorization_server_metadata: json!({"issuer":base.clone(),"token_endpoint":format!("{base}/token")}),
        resource_metadata: serde_json::Value::Null,
    };
    let manager = McpRefreshManager::new_with_options(
        Arc::new(provider),
        reqwest::Client::new(),
        RefreshManagerOptions {
            discover: Some(Arc::new(move |_| {
                let info = info.clone();
                Box::pin(async move { Ok(info) })
            })),
            max_retries: Some(0),
            // The bound is injected: the test proves it is honoured instead of waiting the shipped 15 s.
            request_timeout: Some(std::time::Duration::from_millis(200)),
            ..Default::default()
        },
    );
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), manager.refresh()).await;
    shutdown.send(()).unwrap();
    server.await.unwrap();
    let result = result.expect("the request is bounded, so the refresh ends");
    // Only the error half is formatted: the success half (`OAuthTokens`) has no `Debug`.
    assert!(
        matches!(&result,Err(OAuthRequestError::Flow(error)) if error.oauth_kind==OAuthFailureKind::Transient),
        "a server that never answers is a transient failure, got {:?}",
        result.err()
    );
    // Nothing was refused, so the grant is untouched.
    assert_eq!(
        store.read().unwrap().unwrap().refresh_token.as_deref(),
        Some("fixture-refresh")
    );
}

#[tokio::test]
async fn a_non_forced_refresh_in_flight_hands_back_a_rejected_token_then_refreshes_once() {
    use maho_ext_mcp::auth::{oauth_provider::McpOAuthProvider, token_store::McpTokenStore};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::sync::{Semaphore, mpsc};

    let hits = Arc::new(AtomicUsize::new(0));
    let observed = hits.clone();
    let gate = Arc::new(Semaphore::new(0));
    let gate_handler = gate.clone();
    let (entered, mut requests) = mpsc::unbounded_channel::<()>();
    let entered_handler = entered.clone();

    let app = axum::Router::new().route(
        "/token",
        axum::routing::post(move || {
            let hits = observed.clone();
            let gate = gate_handler.clone();
            let entered = entered_handler.clone();
            async move {
                let n = hits.fetch_add(1, Ordering::SeqCst);
                entered.send(()).unwrap();
                gate.acquire().await.unwrap().forget();
                let body = if n == 0 {
                    json!({"access_token":"fixture-stale","refresh_token":"fixture-next","token_type":"Bearer","expires_in":3600})
                } else {
                    json!({"access_token":"fixture-fresh","refresh_token":"fixture-next","token_type":"Bearer","expires_in":3600})
                };
                (axum::http::StatusCode::OK, axum::Json(body))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (shutdown, closed) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = closed.await;
            })
            .await
            .unwrap();
    });

    let root = tempfile::tempdir().unwrap();
    let store = McpTokenStore::new(root.path(), "joined", &base);
    store
        .write(McpStoredAuth {
            access_token: Some("fixture-old".into()),
            refresh_token: Some("fixture-refresh".into()),
            expires_at: Some(0.0),
            issuer: Some(base.clone()),
            ..Default::default()
        })
        .unwrap();

    let info = OAuthServerInfo {
        authorization_server_url: base.clone(),
        authorization_server_metadata: json!({"issuer":base.clone(),"token_endpoint":format!("{base}/token")}),
        resource_metadata: serde_json::Value::Null,
    };

    let make_manager = || {
        let store = McpTokenStore::new(root.path(), "joined", &base);
        let mut provider = McpOAuthProvider::new(store);
        provider.client_id = Some("fixture-client".into());
        provider.require_https = false;
        let info = info.clone();
        let discover: DiscoverFn = Arc::new(move |_| {
            let info = info.clone();
            Box::pin(async move { Ok(info) })
        });
        McpRefreshManager::new_with_options(
            Arc::new(provider),
            reqwest::Client::new(),
            RefreshManagerOptions {
                discover: Some(discover),
                ..Default::default()
            },
        )
    };

    let first = Arc::new(make_manager());
    let second = Arc::new(make_manager());

    // A non-forced refresh() for token A is started and kept in flight.
    let owner = tokio::spawn({
        let first = first.clone();
        async move { first.refresh().await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();

    // refresh_rejected(A) joins it for the same URL while that refresh is in flight.
    let joined = tokio::spawn({
        let second = second.clone();
        async move { second.refresh_rejected("fixture-stale").await }
    });

    // Let the owner finish, handing back the rejected token A.
    gate.add_permits(1);
    let owner_result = tokio::time::timeout(std::time::Duration::from_secs(5), owner)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(owner_result.access_token, "fixture-stale");

    // The joiner must not accept A: it re-runs one forced refresh under the lock.
    tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    gate.add_permits(1);
    let joined_result = tokio::time::timeout(std::time::Duration::from_secs(5), joined)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_ne!(joined_result.access_token, "fixture-stale");
    assert_eq!(joined_result.access_token, "fixture-fresh");
    // Exactly one more token request (no duplicate forced refresh).
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(!is_refresh_in_progress(&base));

    shutdown.send(()).unwrap();
    server.await.unwrap();
}
