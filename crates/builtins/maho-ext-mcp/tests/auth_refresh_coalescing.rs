use axum::{Form, Json, Router, extract::State, routing::post};
use maho_ext_mcp::auth::{
    oauth::OAuthServerInfo,
    oauth_provider::McpOAuthProvider,
    oauth_refresh::{
        DiscoverFn, McpRefreshManager, RefreshManagerOptions, active_refresh_count,
        is_refresh_in_progress,
    },
    token_store::{McpStoredAuth, McpTokenStore},
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::{Semaphore, mpsc};

#[derive(Clone)]
struct Idp {
    entered: mpsc::UnboundedSender<()>,
    gate: Arc<Semaphore>,
}

async fn token(State(idp): State<Idp>, Form(_form): Form<Vec<(String, String)>>) -> Json<Value> {
    idp.entered.send(()).expect("test fixture");
    idp.gate.acquire().await.expect("test fixture").forget();
    Json(
        json!({"access_token": "fixture-new", "refresh_token": "fixture-next", "token_type": "Bearer", "expires_in": 3600}),
    )
}

struct Fixture {
    base: String,
    entered: mpsc::UnboundedReceiver<()>,
    gate: Arc<Semaphore>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn fixture() -> Fixture {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test fixture");
    let base = format!("http://{}", listener.local_addr().expect("test fixture"));
    let (entered, receiver) = mpsc::unbounded_channel();
    let gate = Arc::new(Semaphore::new(0));
    let app = Router::new().route("/token", post(token)).with_state(Idp {
        entered,
        gate: gate.clone(),
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.expect("test fixture") });
    Fixture {
        base,
        entered: receiver,
        gate,
        task,
    }
}

fn manager(
    root: &std::path::Path,
    name: &str,
    server_url: &str,
    token_url: &str,
) -> McpRefreshManager {
    let store = McpTokenStore::new(root, name, server_url);
    store
        .write(McpStoredAuth {
            access_token: Some("old".into()),
            refresh_token: Some("r".into()),
            expires_at: Some(0.0),
            issuer: Some("http://idp.invalid".into()),
            ..Default::default()
        })
        .expect("test fixture");
    let mut provider = McpOAuthProvider::new(store);
    provider.require_https = false;
    provider.client_id = Some("fixture-client".into());
    let info = OAuthServerInfo {
        authorization_server_url: "http://idp.invalid".into(),
        authorization_server_metadata: json!({"issuer": "http://idp.invalid", "token_endpoint": token_url}),
        resource_metadata: Value::Null,
    };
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
}

async fn wait_entered(fixture: &mut Fixture) {
    tokio::time::timeout(Duration::from_secs(5), fixture.entered.recv())
        .await
        .expect("test fixture")
        .expect("test fixture");
}

#[tokio::test]
async fn two_managers_for_one_url_share_a_single_token_request() {
    let mut fixture = fixture().await;
    let root = tempfile::tempdir().expect("test fixture");
    let url = format!("{}/coalesce-a", fixture.base);
    let token_url = format!("{}/token", fixture.base);
    let first = Arc::new(manager(root.path(), "a", &url, &token_url));
    let second = Arc::new(manager(root.path(), "a", &url, &token_url));
    assert!(!is_refresh_in_progress(&url));

    let (f, s) = (first.clone(), second.clone());
    let one = tokio::spawn(async move { f.force_refresh().await });
    wait_entered(&mut fixture).await;
    assert!(is_refresh_in_progress(&url));
    let two = tokio::spawn(async move { s.force_refresh().await });

    fixture.gate.add_permits(1);
    let (one, two) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(one, two) })
        .await
        .expect("test fixture");
    assert_eq!(
        one.expect("test fixture")
            .expect("test fixture")
            .access_token,
        "fixture-new"
    );
    assert_eq!(
        two.expect("test fixture")
            .expect("test fixture")
            .access_token,
        "fixture-new"
    );
    assert!(
        fixture.entered.try_recv().is_err(),
        "exactly one token request"
    );
    assert!(!is_refresh_in_progress(&url));
}

#[tokio::test]
async fn different_urls_refresh_independently() {
    let mut fixture = fixture().await;
    let root = tempfile::tempdir().expect("test fixture");
    let token_url = format!("{}/token", fixture.base);
    let (url_a, url_b) = (
        format!("{}/indep-a", fixture.base),
        format!("{}/indep-b", fixture.base),
    );
    let a = Arc::new(manager(root.path(), "a", &url_a, &token_url));
    let b = Arc::new(manager(root.path(), "b", &url_b, &token_url));
    let (ta, tb) = (
        tokio::spawn({
            let a = a.clone();
            async move { a.force_refresh().await }
        }),
        tokio::spawn({
            let b = b.clone();
            async move { b.force_refresh().await }
        }),
    );
    wait_entered(&mut fixture).await;
    wait_entered(&mut fixture).await;
    assert!(is_refresh_in_progress(&url_a) && is_refresh_in_progress(&url_b));
    assert!(active_refresh_count() >= 2);
    fixture.gate.add_permits(2);
    tokio::time::timeout(Duration::from_secs(5), async {
        ta.await.expect("test fixture").expect("test fixture");
        tb.await.expect("test fixture").expect("test fixture");
    })
    .await
    .expect("test fixture");
    assert!(!is_refresh_in_progress(&url_a) && !is_refresh_in_progress(&url_b));
}

#[tokio::test]
async fn dropping_the_first_caller_does_not_cancel_the_shared_refresh() {
    let mut fixture = fixture().await;
    let root = tempfile::tempdir().expect("test fixture");
    let url = format!("{}/drop", fixture.base);
    let token_url = format!("{}/token", fixture.base);
    let first = Arc::new(manager(root.path(), "d", &url, &token_url));
    let second = Arc::new(manager(root.path(), "d", &url, &token_url));
    let one = tokio::spawn({
        let first = first.clone();
        async move { first.force_refresh().await }
    });
    wait_entered(&mut fixture).await;
    one.abort();
    let _ = one.await;
    assert!(is_refresh_in_progress(&url));
    let two = tokio::spawn({
        let second = second.clone();
        async move { second.force_refresh().await }
    });
    fixture.gate.add_permits(1);
    let tokens = tokio::time::timeout(Duration::from_secs(5), two)
        .await
        .expect("test fixture")
        .expect("test fixture")
        .expect("test fixture");
    assert_eq!(tokens.access_token, "fixture-new");
    assert!(
        fixture.entered.try_recv().is_err(),
        "no second token request"
    );
    assert!(!is_refresh_in_progress(&url));
}

/// senpi#7859 (`oauth-401-refresh-lock.test.ts`): a refresh a 401 triggers runs under the same coalesced, locked path,
/// and is skipped once another holder of the sign-in stored a newer token — so two sessions never present the same
/// rotating refresh token and the authorization server never revokes the token family.
#[tokio::test]
async fn a_refresh_after_a_401_reuses_the_token_another_holder_stored() {
    let mut fixture = fixture().await;
    let root = tempfile::tempdir().expect("test fixture");
    let url = format!("{}/rejected-token", fixture.base);
    let token_url = format!("{}/token", fixture.base);
    let first = Arc::new(manager(root.path(), "a", &url, &token_url));
    let second = Arc::new(manager(root.path(), "a", &url, &token_url));

    // The first holder meets a 401 and refreshes: one token request, and the store now holds its new token.
    let renewed = tokio::spawn({
        let first = first.clone();
        async move { first.refresh_rejected("old").await }
    });
    wait_entered(&mut fixture).await;
    fixture.gate.add_permits(1);
    let renewed = tokio::time::timeout(Duration::from_secs(5), renewed)
        .await
        .expect("test fixture")
        .expect("test fixture")
        .expect("test fixture");
    assert_eq!(renewed.access_token, "fixture-new");

    // The second holder's refused token was the same one: its refresh is skipped, not sent again.
    let reused = tokio::time::timeout(Duration::from_secs(5), second.refresh_rejected("old"))
        .await
        .expect("test fixture")
        .expect("test fixture");
    assert_eq!(reused.access_token, "fixture-new");
    assert!(
        fixture.entered.try_recv().is_err(),
        "the second 401 must not present the same refresh token again"
    );

    // A holder whose own token was refused still refreshes.
    let fresh = tokio::spawn({
        let second = second.clone();
        async move { second.refresh_rejected("fixture-new").await }
    });
    wait_entered(&mut fixture).await;
    fixture.gate.add_permits(1);
    let fresh = tokio::time::timeout(Duration::from_secs(5), fresh)
        .await
        .expect("test fixture")
        .expect("test fixture")
        .expect("test fixture");
    assert_eq!(fresh.access_token, "fixture-new");
}

/// senpi#7859 (coalesced의 Join::Joined 분기): 합류한 갱신이 거부된 토큰을 돌려주면 잠금 아래에서 한 번 더
/// 강제 갱신한다. 오래되지 않은 토큰 A로 비강제 갱신이 진행 중일 때, A가 거부됐다는 세션이 그 갱신에 합류하면
/// 돌려받는 답은 자기가 거부된 바로 그 A다. 이때 합류한 쪽은 A를 받아들이지 않고 자기 거부로 한 번 더 갱신해야
/// 한다 - 이 경로가 회귀하면 어떤 테스트도 실패하지 않았기 때문에 따로 고정한다.
#[tokio::test]
async fn a_joined_refresh_that_hands_back_the_rejected_token_refreshes_again() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone)]
    struct StaleIdp {
        entered: mpsc::UnboundedSender<()>,
        gate: Arc<Semaphore>,
        answers: Arc<AtomicUsize>,
    }
    async fn stale_token(State(idp): State<StaleIdp>) -> Json<Value> {
        idp.entered.send(()).expect("test fixture");
        idp.gate.acquire().await.expect("test fixture").forget();
        // 첫 응답만 이미 거부된 토큰 A이고, 그 뒤로는 새 토큰을 돌려준다.
        let n = idp.answers.fetch_add(1, Ordering::SeqCst);
        let body = if n == 0 {
            json!({"access_token": "fixture-stale", "refresh_token": "fixture-next", "token_type": "Bearer", "expires_in": 3600})
        } else {
            json!({"access_token": "fixture-fresh", "refresh_token": "fixture-next", "token_type": "Bearer", "expires_in": 3600})
        };
        Json(body)
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test fixture");
    let base = format!("http://{}", listener.local_addr().expect("test fixture"));
    let (entered, mut receiver) = mpsc::unbounded_channel();
    let gate = Arc::new(Semaphore::new(0));
    let answers = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/token", post(stale_token))
        .with_state(StaleIdp {
            entered,
            gate: gate.clone(),
            answers,
        });
    let server =
        tokio::spawn(async move { axum::serve(listener, app).await.expect("test fixture") });

    let root = tempfile::tempdir().expect("test fixture");
    let url = format!("{}/joined-stale", base);
    let token_url = format!("{}/token", base);
    let first = Arc::new(manager(root.path(), "a", &url, &token_url));
    let second = Arc::new(manager(root.path(), "a", &url, &token_url));

    // 오래되지 않은(비강제) 갱신이 시작되지만, 그 답은 이미 거부된 토큰 A다.
    let owner = tokio::spawn({
        let first = first.clone();
        async move { first.force_refresh().await }
    });
    tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("test fixture")
        .expect("test fixture");

    // A가 거부됐다는 세션이 그 진행 중인 갱신에 합류한다. 받은 답이 A이므로 한 번 더 갱신해야 한다.
    let joined = tokio::spawn({
        let second = second.clone();
        async move { second.refresh_rejected("fixture-stale").await }
    });

    // 첫 갱신을 진행시켜 답(A)을 돌려준다.
    gate.add_permits(1);
    let owner = tokio::time::timeout(Duration::from_secs(5), owner)
        .await
        .expect("test fixture")
        .expect("test fixture")
        .expect("test fixture");
    assert_eq!(owner.access_token, "fixture-stale");

    // 합류한 쪽은 A를 돌려받지 않고 자기 거부로 다시 갱신한다 - 두 번째 토큰 요청이 도착해야 한다.
    tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("a joined refresh must not accept the token its own caller was refused")
        .expect("test fixture");
    gate.add_permits(1);
    let joined = tokio::time::timeout(Duration::from_secs(5), joined)
        .await
        .expect("test fixture")
        .expect("test fixture")
        .expect("test fixture");
    assert_ne!(joined.access_token, "fixture-stale");
    assert_eq!(joined.access_token, "fixture-fresh");
    assert!(!is_refresh_in_progress(&url));
    server.abort();
}
