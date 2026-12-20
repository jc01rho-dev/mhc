//! Port of senpi packages/ai/test/google-per-user-quota-oauth.test.ts.
//!
//! Every value below is fake; no real Google client exists here. The token endpoint is a scripted
//! `OAuthTransport` and the callback is a real loopback request, so the whole sign-in runs without
//! network access to Google.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::auth::oauth::transport::{HttpRequest, HttpResponse};
use crate::auth::secret_store::SecretStore;
use crate::auth::types::{AuthInteraction, AuthPrompt, AuthPromptKind};
use crate::utils::abort::AbortController;
use crate::utils::oauth_refresh_error::OAuthReauthorizationRequiredError;

use super::*;

const CLIENT_ID: &str = "fake-client-id.example.invalid";
const CLIENT_SECRET: &str = "fake-client-secret";
const START_MS: f64 = 1_800_000_000_000.0;
const BOUND: Duration = Duration::from_secs(10);

fn json_response(status: u16, body: Value, extra: Vec<(&str, &str)>) -> HttpResponse {
    let mut headers = vec![("content-type".to_owned(), "application/json".to_owned())];
    for (name, value) in extra {
        headers.push((name.to_owned(), value.to_owned()));
    }
    HttpResponse {
        status,
        headers,
        body: body.to_string(),
    }
}

fn id_token(claims: Value) -> String {
    let header =
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({ "alg": "none" })).expect("header"));
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).expect("claims"));
    format!("{header}.{payload}.x")
}

fn valid_claims(nonce: &str) -> Value {
    let exp = (START_MS / 1000.0) as i64 + 3600;
    json!({
        "iss": "https://accounts.google.com",
        "aud": CLIENT_ID,
        "sub": "subject-1",
        "email": "user@example.com",
        "nonce": nonce,
        "exp": exp,
    })
}

fn exchange_success(nonce: &str, headers: Vec<(&str, &str)>) -> HttpResponse {
    json_response(
        200,
        json!({
            "access_token": "access-token-1",
            "refresh_token": "refresh-token-secret",
            "expires_in": 3599,
            "scope": GOOGLE_PER_USER_QUOTA_SCOPES,
            "token_type": "DPoP",
            "id_token": id_token(valid_claims(nonce)),
        }),
        headers,
    )
}

fn form_params(request: &HttpRequest) -> HashMap<String, String> {
    url::form_urlencoded::parse(request.body.as_deref().unwrap_or("").as_bytes())
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect()
}

fn dpop_claims(request: &HttpRequest) -> Value {
    let proof = request
        .headers
        .iter()
        .find(|(name, _)| name == "DPoP")
        .map(|(_, value)| value.clone())
        .expect("DPoP proof header");
    let payload = proof.split('.').nth(1).expect("DPoP payload");
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).expect("base64url payload"))
        .expect("DPoP claims")
}

struct MockTokenEndpoint {
    requests: Mutex<Vec<HttpRequest>>,
    replies: Mutex<VecDeque<HttpResponse>>,
    nonce: Mutex<String>,
    scope: Mutex<String>,
    issued: AtomicUsize,
    clock: Mutex<f64>,
    claim_overrides: Mutex<Map<String, Value>>,
}

impl MockTokenEndpoint {
    fn new() -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            replies: Mutex::new(VecDeque::new()),
            nonce: Mutex::new(String::new()),
            scope: Mutex::new(GOOGLE_PER_USER_QUOTA_SCOPES.to_owned()),
            issued: AtomicUsize::new(0),
            clock: Mutex::new(START_MS),
            claim_overrides: Mutex::new(Map::new()),
        }
    }

    fn now_ms(&self) -> f64 {
        *self.clock.lock().unwrap()
    }

    fn set_clock(&self, value: f64) {
        *self.clock.lock().unwrap() = value;
    }

    fn advance(&self, delta: f64) {
        *self.clock.lock().unwrap() += delta;
    }

    fn push_reply(&self, reply: HttpResponse) {
        self.replies.lock().unwrap().push_back(reply);
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn override_claim(&self, name: &str, value: Value) {
        self.claim_overrides
            .lock()
            .unwrap()
            .insert(name.to_owned(), value);
    }

    fn default_reply(&self, request: &HttpRequest) -> HttpResponse {
        let params = form_params(request);
        let issued = self.issued.fetch_add(1, Ordering::SeqCst) + 1;
        let access = format!("access-token-{issued}");
        if params.get("grant_type").map(String::as_str) == Some("refresh_token") {
            return json_response(
                200,
                json!({ "access_token": access, "expires_in": 3599, "token_type": "Bearer" }),
                Vec::new(),
            );
        }
        let mut claims = valid_claims(&self.nonce.lock().unwrap().clone());
        if let Value::Object(map) = &mut claims {
            for (name, value) in self.claim_overrides.lock().unwrap().iter() {
                map.insert(name.clone(), value.clone());
            }
        }
        let scope = self.scope.lock().unwrap().clone();
        json_response(
            200,
            json!({
                "access_token": access,
                "refresh_token": "refresh-token-secret",
                "expires_in": 3599,
                "scope": scope,
                "token_type": "DPoP",
                "id_token": id_token(claims),
            }),
            Vec::new(),
        )
    }
}

#[async_trait]
impl OAuthTransport for MockTokenEndpoint {
    fn now_ms(&self) -> f64 {
        *self.clock.lock().unwrap()
    }

    async fn execute(
        &self,
        request: HttpRequest,
        _signal: &AbortSignal,
    ) -> anyhow::Result<HttpResponse> {
        self.requests.lock().unwrap().push(request.clone());
        if let Some(reply) = self.replies.lock().unwrap().pop_front() {
            return Ok(reply);
        }
        Ok(self.default_reply(&request))
    }
}

#[derive(Default)]
struct FakeKeyring {
    entries: Mutex<HashMap<String, String>>,
    fail_writes: AtomicBool,
}

#[async_trait]
impl SecretStore for FakeKeyring {
    async fn get(&self, name: &str) -> anyhow::Result<Option<String>> {
        Ok(self.entries.lock().unwrap().get(name).cloned())
    }

    async fn set(&self, name: &str, value: &str) -> anyhow::Result<()> {
        if self.fail_writes.load(Ordering::SeqCst) {
            anyhow::bail!("no keyring daemon");
        }
        self.entries
            .lock()
            .unwrap()
            .insert(name.to_owned(), value.to_owned());
        Ok(())
    }

    async fn delete(&self, name: &str) -> anyhow::Result<()> {
        self.entries.lock().unwrap().remove(name);
        Ok(())
    }
}

enum PromptBehavior {
    Pending,
    Answer(Box<dyn Fn(&str) -> String + Send + Sync>),
}

struct TestInteraction {
    signal: AbortSignal,
    events: Arc<Mutex<Vec<AuthEvent>>>,
    auth_url: Arc<Mutex<Option<String>>>,
    authorize_tx: mpsc::UnboundedSender<String>,
    mock: Arc<MockTokenEndpoint>,
    prompt: PromptBehavior,
}

#[async_trait]
impl AuthInteraction for TestInteraction {
    fn signal(&self) -> Option<AbortSignal> {
        Some(self.signal.clone())
    }

    async fn prompt(&self, prompt: AuthPrompt) -> anyhow::Result<String> {
        if !matches!(prompt.kind, AuthPromptKind::ManualCode { .. }) {
            anyhow::bail!("Unexpected prompt");
        }
        match &self.prompt {
            PromptBehavior::Pending => std::future::pending::<anyhow::Result<String>>().await,
            PromptBehavior::Answer(build) => {
                let auth_url = self.auth_url.lock().unwrap().clone().unwrap_or_default();
                Ok(build(&auth_url))
            }
        }
    }

    fn notify(&self, event: AuthEvent) {
        if let AuthEvent::AuthUrl { url, .. } = &event {
            if let Ok(parsed) = Url::parse(url) {
                if let Some((_, nonce)) = parsed.query_pairs().find(|(key, _)| key == "nonce") {
                    *self.mock.nonce.lock().unwrap() = nonce.into_owned();
                }
            }
            *self.auth_url.lock().unwrap() = Some(url.clone());
            let _ = self.authorize_tx.send(url.clone());
        }
        self.events.lock().unwrap().push(event);
    }
}

struct LoginRun {
    oauth: Arc<dyn OAuthAuth>,
    handle: JoinHandle<anyhow::Result<OAuthCredential>>,
    authorize_rx: mpsc::UnboundedReceiver<String>,
    events: Arc<Mutex<Vec<AuthEvent>>>,
    mock: Arc<MockTokenEndpoint>,
    keyring: Arc<FakeKeyring>,
}

fn harness(prompt: PromptBehavior) -> LoginRun {
    let mock = Arc::new(MockTokenEndpoint::new());
    let keyring = Arc::new(FakeKeyring::default());
    let (authorize_tx, authorize_rx) = mpsc::unbounded_channel();
    let controller = AbortController::new();
    let signal = controller.signal();
    let events = Arc::new(Mutex::new(Vec::new()));
    let inner = Arc::new(TestInteraction {
        signal: signal.clone(),
        events: events.clone(),
        auth_url: Arc::new(Mutex::new(None)),
        authorize_tx,
        mock: mock.clone(),
        prompt,
    });
    let interaction = ProviderAuthInteraction::new(signal, inner);
    let oauth = create_google_per_user_quota_oauth(GooglePerUserQuotaOAuthOptions {
        client: GooglePerUserQuotaClient {
            client_id: CLIENT_ID.to_owned(),
            client_secret: CLIENT_SECRET.to_owned(),
        },
        secret_store: keyring.clone(),
        authorize_url: Some("https://accounts.example.invalid/auth".to_owned()),
        token_url: Some("https://oauth.test/token".to_owned()),
        transport: mock.clone(),
    });
    let task_oauth = oauth.clone();
    let handle = tokio::spawn(async move { task_oauth.login(&interaction).await });
    LoginRun {
        oauth,
        handle,
        authorize_rx,
        events,
        mock,
        keyring,
    }
}

impl LoginRun {
    async fn authorize_url(&mut self) -> Url {
        let raw = tokio::time::timeout(BOUND, self.authorize_rx.recv())
            .await
            .expect("bounded wait")
            .expect("authorize url");
        Url::parse(&raw).expect("authorize url")
    }

    async fn finish(&mut self) -> anyhow::Result<OAuthCredential> {
        tokio::time::timeout(BOUND, &mut self.handle)
            .await
            .expect("bounded wait")
            .expect("login task")
    }
}

fn query_param(url: &Url, name: &str) -> String {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default()
}

async fn callback(authorize: &Url, params: &[(&str, &str)]) -> reqwest::Response {
    let mut url = Url::parse(&query_param(authorize, "redirect_uri")).expect("redirect uri");
    {
        let mut query = url.query_pairs_mut();
        for (key, value) in params {
            query.append_pair(key, value);
        }
    }
    reqwest::get(url).await.expect("callback request")
}

async fn sign_in() -> (OAuthCredential, Url, LoginRun) {
    let mut run = harness(PromptBehavior::Pending);
    let authorize = run.authorize_url().await;
    let state = query_param(&authorize, "state");
    let response = callback(&authorize, &[("code", "auth-code-1"), ("state", &state)]).await;
    assert_eq!(response.status().as_u16(), 200);
    let credential = run.finish().await.expect("sign-in credential");
    (credential, authorize, run)
}

#[tokio::test]
async fn authorize_request_uses_pkce_state_nonce_and_shows_the_unpaid_notice() {
    let (credential, authorize, run) = sign_in().await;
    assert_eq!(authorize.scheme(), "https");
    assert_eq!(authorize.host_str(), Some("accounts.example.invalid"));
    assert_eq!(authorize.path(), "/auth");
    assert_eq!(query_param(&authorize, "client_id"), CLIENT_ID);
    assert_eq!(query_param(&authorize, "response_type"), "code");
    assert_eq!(
        query_param(&authorize, "scope"),
        "openid email profile https://www.googleapis.com/auth/generative-language.peruserquota"
    );
    assert_eq!(query_param(&authorize, "code_challenge_method"), "S256");
    let redirect_uri = query_param(&authorize, "redirect_uri");
    assert!(
        redirect_uri.starts_with("http://127.0.0.1:") && redirect_uri.ends_with("/oauth2callback"),
        "{redirect_uri}"
    );
    assert!(query_param(&authorize, "state").len() >= 32);
    assert!(query_param(&authorize, "nonce").len() >= 32);

    let events = run.events.lock().unwrap().clone();
    let url_index = events
        .iter()
        .position(|event| matches!(event, AuthEvent::AuthUrl { .. }))
        .expect("auth url event");
    let notice_index = events
        .iter()
        .position(|event| {
            matches!(event, AuthEvent::Info { links, .. } if links.as_ref().is_some_and(|links| links
                .iter()
                .any(|link| link.url.contains("unpaid-services"))))
        })
        .expect("unpaid services notice");
    assert!(notice_index > url_index, "{events:?}");

    let requests = run.mock.requests();
    assert_eq!(requests.len(), 1);
    let exchange = form_params(&requests[0]);
    assert_eq!(
        exchange.get("grant_type").map(String::as_str),
        Some("authorization_code")
    );
    assert_eq!(
        exchange.get("code").map(String::as_str),
        Some("auth-code-1")
    );
    assert_eq!(
        exchange.get("redirect_uri").map(String::as_str),
        Some(redirect_uri.as_str())
    );
    assert_eq!(
        exchange.get("client_id").map(String::as_str),
        Some(CLIENT_ID)
    );
    let verifier = exchange.get("code_verifier").expect("code verifier");
    assert_eq!(
        query_param(&authorize, "code_challenge"),
        URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
    );
    assert_eq!(credential.get_extra_str("subject"), Some("subject-1"));
    assert_eq!(credential.get_extra_str("clientId"), Some(CLIENT_ID));
}

#[tokio::test]
async fn tokens_stay_in_the_keyring_and_model_calls_use_a_bearer_token() {
    let (credential, _authorize, run) = sign_in().await;
    let stored = serde_json::to_string(&credential).expect("credential json");
    assert!(!stored.contains("access-token-1"), "{stored}");
    assert!(!stored.contains("refresh-token-secret"), "{stored}");
    assert!(credential.access.starts_with("keyring:"), "{stored}");
    assert!(credential.refresh.starts_with("keyring:"), "{stored}");
    let secrets = run
        .keyring
        .entries
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect::<Vec<String>>()
        .join("");
    assert!(secrets.contains("access-token-1"));
    assert!(secrets.contains("refresh-token-secret"));

    let auth = run.oauth.to_auth(&credential).await.expect("request auth");
    let headers = auth.headers.expect("headers");
    assert_eq!(
        headers.get("Authorization").cloned().flatten().as_deref(),
        Some("Bearer access-token-1")
    );
}

#[tokio::test]
async fn callback_with_another_sign_in_state_is_refused_and_one_code_is_exchanged() {
    let mut run = harness(PromptBehavior::Pending);
    let authorize = run.authorize_url().await;
    let state = query_param(&authorize, "state");
    let refused = callback(&authorize, &[("code", "forged"), ("state", "someone-else")]).await;
    assert_eq!(refused.status().as_u16(), 400);
    let accepted = callback(&authorize, &[("code", "auth-code-1"), ("state", &state)]).await;
    assert_eq!(accepted.status().as_u16(), 200);
    run.finish().await.expect("sign-in credential");
    let codes: Vec<String> = run
        .mock
        .requests()
        .iter()
        .filter_map(|request| form_params(request).get("code").cloned())
        .collect();
    assert_eq!(codes, vec!["auth-code-1".to_owned()]);
}

#[tokio::test]
async fn pasted_redirect_url_with_a_wrong_state_is_refused() {
    let build = |url: &str| {
        let authorize = Url::parse(url).expect("authorize url");
        let redirect_uri = query_param(&authorize, "redirect_uri");
        format!("{redirect_uri}?code=pasted&state=wrong")
    };
    let mut run = harness(PromptBehavior::Answer(Box::new(build)));
    let error = run.finish().await.expect_err("state mismatch");
    assert!(error.to_string().contains("state"), "{error}");
    assert!(run.mock.requests().is_empty());
}

#[tokio::test]
async fn id_token_claims_are_validated_before_anything_is_stored() {
    let cases = [
        ("audience", json!({ "aud": "another-client" })),
        ("nonce", json!({ "nonce": "replayed" })),
        (
            "issuer",
            json!({ "iss": "https://accounts.example.invalid" }),
        ),
        (
            "expiry",
            json!({ "exp": (START_MS / 1000.0) as i64 - 3600 }),
        ),
    ];
    for (name, overrides) in cases {
        let mut run = harness(PromptBehavior::Pending);
        let authorize = run.authorize_url().await;
        if let Value::Object(map) = overrides {
            for (key, value) in map {
                run.mock.override_claim(&key, value);
            }
        }
        let state = query_param(&authorize, "state");
        let response = callback(&authorize, &[("code", "auth-code-1"), ("state", &state)]).await;
        assert_eq!(response.status().as_u16(), 502, "{name}");
        let error = run.finish().await.expect_err(name);
        assert!(error.to_string().contains("ID token"), "{name}: {error}");
        assert!(
            run.keyring.entries.lock().unwrap().is_empty(),
            "{name}: nothing must be stored"
        );
    }
}

#[tokio::test]
async fn a_grant_without_the_quota_scope_is_refused() {
    let mut run = harness(PromptBehavior::Pending);
    let authorize = run.authorize_url().await;
    *run.mock.scope.lock().unwrap() = "openid email profile".to_owned();
    let state = query_param(&authorize, "state");
    let response = callback(&authorize, &[("code", "auth-code-1"), ("state", &state)]).await;
    assert_eq!(response.status().as_u16(), 502);
    let error = run.finish().await.expect_err("scope refusal");
    assert!(
        error.to_string().contains("Google AI Ultra plan"),
        "{error}"
    );
    assert!(run.keyring.entries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn code_exchange_retries_with_the_server_nonce() {
    let mut run = harness(PromptBehavior::Pending);
    let authorize = run.authorize_url().await;
    let nonce = query_param(&authorize, "nonce");
    let state = query_param(&authorize, "state");
    run.mock.push_reply(json_response(
        400,
        json!({ "error": "use_dpop_nonce" }),
        vec![("DPoP-Nonce", "nonce-1")],
    ));
    run.mock
        .push_reply(exchange_success(&nonce, vec![("DPoP-Nonce", "nonce-2")]));
    let response = callback(&authorize, &[("code", "auth-code-1"), ("state", &state)]).await;
    assert_eq!(response.status().as_u16(), 200);
    run.finish().await.expect("sign-in credential");
    let requests = run.mock.requests();
    assert_eq!(requests.len(), 2);
    assert!(dpop_claims(&requests[0]).get("nonce").is_none());
    assert_eq!(dpop_claims(&requests[1])["nonce"].as_str(), Some("nonce-1"));
    assert_eq!(
        dpop_claims(&requests[1])["jti"].as_str(),
        dpop_claims(&requests[0])["jti"].as_str()
    );
}

#[tokio::test]
async fn the_exchange_nonce_is_sent_with_the_first_refresh() {
    for challenge in [false, true] {
        let mut run = harness(PromptBehavior::Pending);
        let authorize = run.authorize_url().await;
        let nonce = query_param(&authorize, "nonce");
        let state = query_param(&authorize, "state");
        let mut expected_requests = 2;
        if challenge {
            run.mock.push_reply(json_response(
                400,
                json!({ "error": "use_dpop_nonce" }),
                vec![("DPoP-Nonce", "challenge-nonce")],
            ));
            expected_requests = 3;
        }
        run.mock.push_reply(exchange_success(
            &nonce,
            vec![("DPoP-Nonce", "exchange-nonce")],
        ));
        let response = callback(&authorize, &[("code", "auth-code-1"), ("state", &state)]).await;
        assert_eq!(response.status().as_u16(), 200, "challenge={challenge}");
        let credential = run.finish().await.expect("sign-in credential");
        let signal = AbortController::new().signal();
        run.oauth
            .refresh(&credential, &signal)
            .await
            .expect("refresh");
        let requests = run.mock.requests();
        assert_eq!(requests.len(), expected_requests, "challenge={challenge}");
        let last = requests.last().expect("refresh request");
        let form = form_params(last);
        assert_eq!(
            form.get("grant_type").map(String::as_str),
            Some("refresh_token")
        );
        assert_eq!(
            dpop_claims(last)["nonce"].as_str(),
            Some("exchange-nonce"),
            "challenge={challenge}"
        );
    }
}

#[tokio::test]
async fn refresh_rotates_handles_and_reuses_the_stored_nonce() {
    let (credential, _authorize, run) = sign_in().await;
    run.mock.advance(3_600_000.0);
    run.mock.push_reply(json_response(
        400,
        json!({ "error": "use_dpop_nonce" }),
        vec![("DPoP-Nonce", "nonce-r")],
    ));
    let signal = AbortController::new().signal();
    let refreshed = run
        .oauth
        .refresh(&credential, &signal)
        .await
        .expect("refresh");
    let requests = run.mock.requests();
    assert_eq!(requests.len(), 3);
    let first = form_params(&requests[1]);
    assert_eq!(
        first.get("grant_type").map(String::as_str),
        Some("refresh_token")
    );
    assert_eq!(
        first.get("refresh_token").map(String::as_str),
        Some("refresh-token-secret")
    );
    assert_ne!(
        dpop_claims(&requests[1])["jti"].as_str(),
        dpop_claims(&requests[0])["jti"].as_str()
    );
    assert_eq!(dpop_claims(&requests[2])["nonce"].as_str(), Some("nonce-r"));
    assert_ne!(
        dpop_claims(&requests[2])["jti"].as_str(),
        dpop_claims(&requests[1])["jti"].as_str()
    );
    assert_eq!(refreshed.expires, run.mock.now_ms() + 3599.0 * 1000.0);
    assert_ne!(refreshed.access, credential.access);
    assert!(
        !serde_json::to_string(&refreshed)
            .expect("refreshed json")
            .contains("access-token-2")
    );
    let auth = run.oauth.to_auth(&refreshed).await.expect("request auth");
    let headers = auth.headers.expect("headers");
    assert_eq!(
        headers.get("Authorization").cloned().flatten().as_deref(),
        Some("Bearer access-token-2")
    );

    let signal = AbortController::new().signal();
    run.oauth
        .refresh(&refreshed, &signal)
        .await
        .expect("second refresh");
    let requests = run.mock.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(dpop_claims(&requests[3])["nonce"].as_str(), Some("nonce-r"));
}

#[tokio::test]
async fn clock_skew_refresh_retries_with_the_server_date() {
    let (credential, _authorize, run) = sign_in().await;
    let server_time = "Tue, 14 Nov 2023 22:13:20 GMT";
    let expected = chrono::DateTime::parse_from_rfc2822(server_time)
        .expect("server date")
        .timestamp() as u64;
    run.mock.push_reply(json_response(
        400,
        json!({ "error": "invalid_dpop_proof" }),
        vec![("Date", server_time)],
    ));
    let signal = AbortController::new().signal();
    run.oauth
        .refresh(&credential, &signal)
        .await
        .expect("refresh");
    let requests = run.mock.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(dpop_claims(&requests[2])["iat"].as_u64(), Some(expected));
}

#[tokio::test]
async fn refused_refresh_and_expired_grant_require_a_new_sign_in() {
    let (credential, _authorize, run) = sign_in().await;
    run.mock.push_reply(json_response(
        400,
        json!({ "error": "invalid_grant" }),
        Vec::new(),
    ));
    let signal = AbortController::new().signal();
    let error = run
        .oauth
        .refresh(&credential, &signal)
        .await
        .expect_err("refused refresh");
    assert!(
        error.to_string().to_lowercase().contains("sign in again"),
        "{error}"
    );
    assert!(
        error
            .downcast_ref::<GooglePerUserQuotaSignInRequiredError>()
            .is_some(),
        "{error}"
    );
    assert!(
        error.chain().any(|cause| cause
            .downcast_ref::<OAuthReauthorizationRequiredError>()
            .is_some()),
        "{error}"
    );

    let (credential, _authorize, run) = sign_in().await;
    run.mock
        .set_clock(START_MS + GOOGLE_PER_USER_QUOTA_GRANT_LIFETIME_MS);
    let signal = AbortController::new().signal();
    let error = run
        .oauth
        .refresh(&credential, &signal)
        .await
        .expect_err("expired grant");
    let message = error.to_string().to_lowercase();
    assert!(
        message.contains("7 days") && message.contains("sign in again"),
        "{error}"
    );
    let error = run
        .oauth
        .to_auth(&credential)
        .await
        .expect_err("expired grant auth");
    assert!(error.to_string().to_lowercase().contains("sign in again"));
    assert_eq!(run.mock.requests().len(), 1);
}

#[tokio::test]
async fn missing_keyring_entry_requires_a_new_sign_in() {
    let (credential, _authorize, run) = sign_in().await;
    run.keyring.entries.lock().unwrap().clear();
    let error = run
        .oauth
        .to_auth(&credential)
        .await
        .expect_err("missing keyring entry");
    assert!(error.to_string().to_lowercase().contains("sign in again"));
    let signal = AbortController::new().signal();
    let error = run
        .oauth
        .refresh(&credential, &signal)
        .await
        .expect_err("missing keyring entry refresh");
    assert!(
        error.chain().any(|cause| cause
            .downcast_ref::<OAuthReauthorizationRequiredError>()
            .is_some()),
        "{error}"
    );
}

#[tokio::test]
async fn keyring_write_failure_fails_the_sign_in_and_sign_out_removes_the_entry() {
    let mut run = harness(PromptBehavior::Pending);
    run.keyring.fail_writes.store(true, Ordering::SeqCst);
    let authorize = run.authorize_url().await;
    let state = query_param(&authorize, "state");
    let response = callback(&authorize, &[("code", "auth-code-1"), ("state", &state)]).await;
    assert_eq!(response.status().as_u16(), 502);
    let error = run.finish().await.expect_err("keyring failure");
    assert!(
        error.to_string().to_lowercase().contains("keyring"),
        "{error}"
    );

    let (credential, _authorize, run) = sign_in().await;
    assert_eq!(run.keyring.entries.lock().unwrap().len(), 1);
    assert!(run.oauth.has_revoke());
    let result = run.oauth.revoke(&credential, None).await.expect("sign-out");
    assert_eq!(result, OAuthRevocationResult::RemoteRevocationUnconfirmed);
    assert!(run.keyring.entries.lock().unwrap().is_empty());
}
