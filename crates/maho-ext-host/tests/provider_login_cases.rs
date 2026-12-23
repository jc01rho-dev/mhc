use super::{Fixture, OTHER_PROVIDER};
use maho_ai::auth::types::{AuthEvent, AuthInteraction, AuthPrompt, AuthType};
use maho_ai::compat::extension_oauth_types::{
    OAuthAuthInfo, OAuthDeviceCodeInfo, OAuthLoginCallbacks, OAuthPrompt, OAuthSelectPrompt,
};
use maho_ai::utils::abort::{AbortController, AbortSignal};
use maho_omo_claude_code::{CLAUDE_CODE_EXECUTABLE_ENV, CLAUDE_CODE_PROVIDER};
use std::sync::{Arc, Mutex, atomic::Ordering};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(5);

struct Interaction {
    controller: AbortController,
    progress: Mutex<Vec<String>>,
}
impl Interaction {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            controller: AbortController::new(),
            progress: Mutex::new(Vec::new()),
        })
    }
}
#[async_trait::async_trait]
impl AuthInteraction for Interaction {
    fn signal(&self) -> Option<AbortSignal> {
        Some(self.controller.signal())
    }
    async fn prompt(&self, _: AuthPrompt) -> anyhow::Result<String> {
        anyhow::bail!("unexpected login prompt")
    }
    fn notify(&self, event: AuthEvent) {
        if let AuthEvent::Progress { message } = event {
            self.progress.lock().expect("progress").push(message);
        }
    }
}
impl OAuthLoginCallbacks for Interaction {
    fn on_auth(&self, _: OAuthAuthInfo) {}
    fn on_device_code(&self, _: OAuthDeviceCodeInfo) {}
    fn on_prompt(&self, _: OAuthPrompt) -> maho_ai::types::BoxFuture<'_, String> {
        Box::pin(async { panic!("unexpected login prompt") })
    }
    fn on_select(&self, _: OAuthSelectPrompt) -> maho_ai::types::BoxFuture<'_, Option<String>> {
        Box::pin(async { panic!("unexpected login selection") })
    }
    fn on_progress(&self, message: &str) {
        self.progress
            .lock()
            .expect("progress")
            .push(message.to_owned());
    }
    fn signal(&self) -> Option<AbortSignal> {
        Some(self.controller.signal())
    }
}

#[tokio::test]
async fn registered_oauth_login_waits_for_install_and_receives_progress() {
    let mut fixture = Fixture::new();
    let interaction = Interaction::new();
    let runtime = fixture.runtime.clone();
    let login_interaction = Arc::clone(&interaction);
    let login = tokio::spawn(async move {
        runtime
            .login(CLAUDE_CODE_PROVIDER, AuthType::OAuth, login_interaction)
            .await
    });
    tokio::time::timeout(WAIT, fixture.started.recv())
        .await
        .expect("download start timeout")
        .expect("download started");
    assert_eq!(fixture.login_calls.load(Ordering::SeqCst), 0);
    assert!(
        fixture
            .environment
            .lock()
            .unwrap()
            .get(CLAUDE_CODE_EXECUTABLE_ENV)
            .is_none()
    );
    fixture.release.notify_one();
    tokio::time::timeout(WAIT, login)
        .await
        .expect("login timeout")
        .expect("login task")
        .expect("login succeeds");
    assert_eq!(fixture.login_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 1);
    assert!(interaction.progress.lock().expect("progress").len() >= 2);
    let path = fixture
        .environment
        .lock()
        .unwrap()
        .get(CLAUDE_CODE_EXECUTABLE_ENV)
        .cloned()
        .expect("installed executable");
    assert_eq!(
        std::fs::read(path).expect("executable bytes"),
        b"fixture executable\n"
    );
    tokio::time::timeout(
        WAIT,
        fixture
            .runtime
            .login(CLAUDE_CODE_PROVIDER, AuthType::OAuth, Interaction::new()),
    )
    .await
    .expect("subsequent login timeout")
    .expect("subsequent login");
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn other_provider_login_does_not_download_claude() {
    let fixture = Fixture::new();
    tokio::time::timeout(
        WAIT,
        fixture
            .runtime
            .login(OTHER_PROVIDER, AuthType::OAuth, Interaction::new()),
    )
    .await
    .expect("other provider login timeout")
    .expect("other provider login");
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 0);
    assert!(
        fixture
            .environment
            .lock()
            .unwrap()
            .get(CLAUDE_CODE_EXECUTABLE_ENV)
            .is_none()
    );
}

#[tokio::test]
async fn a_login_start_handler_reads_the_bound_system_prompt() {
    let mut fixture = Fixture::new();
    fixture
        .runner
        .bind_context_actions(crate::runner::bound_context_actions())
        .expect("bind context actions");
    tokio::time::timeout(
        WAIT,
        fixture
            .runtime
            .login(OTHER_PROVIDER, AuthType::OAuth, Interaction::new()),
    )
    .await
    .expect("login timeout")
    .expect("login");
    assert_eq!(
        *fixture.login_prompts.lock().expect("prompts"),
        ["live prompt"]
    );
}

#[tokio::test]
async fn cancelling_login_leaves_shared_download_available_to_the_next_login() {
    let mut fixture = Fixture::new();
    let cancelled = Interaction::new();
    let storage = Arc::clone(&fixture.runtime.credentials);
    let first_interaction = Arc::clone(&cancelled);
    let first =
        tokio::spawn(async move { storage.login(CLAUDE_CODE_PROVIDER, first_interaction).await });
    tokio::time::timeout(WAIT, fixture.started.recv())
        .await
        .expect("download start timeout")
        .expect("download started");
    cancelled.controller.abort(None);
    assert!(
        tokio::time::timeout(WAIT, first)
            .await
            .expect("cancel timeout")
            .expect("login task")
            .is_err()
    );
    assert_eq!(fixture.login_calls.load(Ordering::SeqCst), 0);
    assert!(
        fixture
            .environment
            .lock()
            .unwrap()
            .get(CLAUDE_CODE_EXECUTABLE_ENV)
            .is_none()
    );
    let next_interaction = Interaction::new();
    let next_interaction_for_join = Arc::clone(&next_interaction);
    let next = fixture.runtime.login(
        CLAUDE_CODE_PROVIDER,
        AuthType::OAuth,
        next_interaction_for_join,
    );
    tokio::pin!(next);
    std::future::poll_fn(|cx| {
        assert!(std::future::Future::poll(next.as_mut(), cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 1);
    fixture.release.notify_one();
    tokio::time::timeout(WAIT, next)
        .await
        .expect("next login timeout")
        .expect("next login succeeds");
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.login_calls.load(Ordering::SeqCst), 1);
    assert!(
        !next_interaction
            .progress
            .lock()
            .expect("progress")
            .is_empty(),
        "joining login receives progress"
    );
}

#[tokio::test]
async fn cancelling_login_joiner_receives_shared_download_failure() {
    let mut fixture = Fixture::new();
    fixture.fail_next_download.store(true, Ordering::SeqCst);
    let cancelled = Interaction::new();
    let storage = Arc::clone(&fixture.runtime.credentials);
    let first_interaction = Arc::clone(&cancelled);
    let first =
        tokio::spawn(async move { storage.login(CLAUDE_CODE_PROVIDER, first_interaction).await });
    tokio::time::timeout(WAIT, fixture.started.recv())
        .await
        .expect("download start timeout")
        .expect("download started");
    cancelled.controller.abort(None);
    assert!(
        tokio::time::timeout(WAIT, first)
            .await
            .expect("cancel timeout")
            .expect("login task")
            .is_err()
    );
    let joining = Interaction::new();
    let joining_for_login = Arc::clone(&joining);
    let next = fixture
        .runtime
        .login(CLAUDE_CODE_PROVIDER, AuthType::OAuth, joining_for_login);
    tokio::pin!(next);
    std::future::poll_fn(|cx| {
        assert!(std::future::Future::poll(next.as_mut(), cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 1);
    fixture.release.notify_one();
    assert!(
        tokio::time::timeout(WAIT, next)
            .await
            .expect("joiner login timeout")
            .is_err()
    );
    assert!(
        !joining.progress.lock().expect("progress").is_empty(),
        "joining login receives shared download failure"
    );
}

#[tokio::test]
async fn failed_download_is_reported_and_the_next_login_retries() {
    let mut fixture = Fixture::new();
    fixture.fail_next_download.store(true, Ordering::SeqCst);
    let interaction = Interaction::new();
    let first_interaction = Arc::clone(&interaction);
    let runtime = fixture.runtime.clone();
    let first = tokio::spawn(async move {
        runtime
            .login(CLAUDE_CODE_PROVIDER, AuthType::OAuth, first_interaction)
            .await
    });
    tokio::time::timeout(WAIT, fixture.started.recv())
        .await
        .expect("first download timeout")
        .expect("first download started");
    fixture.release.notify_one();
    assert!(
        tokio::time::timeout(WAIT, first)
            .await
            .expect("first login timeout")
            .expect("first login task")
            .is_err()
    );
    assert!(
        fixture
            .environment
            .lock()
            .unwrap()
            .get(CLAUDE_CODE_EXECUTABLE_ENV)
            .is_none()
    );
    assert!(interaction.progress.lock().expect("progress").len() >= 2);
    let runtime = fixture.runtime.clone();
    let retry = tokio::spawn(async move {
        runtime
            .login(CLAUDE_CODE_PROVIDER, AuthType::OAuth, Interaction::new())
            .await
    });
    tokio::time::timeout(WAIT, fixture.started.recv())
        .await
        .expect("retry download timeout")
        .expect("retry download started");
    fixture.release.notify_one();
    tokio::time::timeout(WAIT, retry)
        .await
        .expect("retry login timeout")
        .expect("retry login task")
        .expect("retry succeeds");
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn already_cancelled_storage_login_does_not_start_a_download() {
    let fixture = Fixture::new();
    let interaction = Interaction::new();
    interaction.controller.abort(None);
    assert!(
        tokio::time::timeout(
            WAIT,
            fixture
                .runtime
                .credentials
                .login(CLAUDE_CODE_PROVIDER, interaction),
        )
        .await
        .expect("cancelled login timeout")
        .is_err()
    );
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.login_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn dropping_runner_and_model_runtime_releases_registered_oauth() {
    let fixture = Fixture::new();
    let oauth = fixture.oauth.clone();
    drop(fixture);
    assert!(
        oauth.upgrade().is_none(),
        "provider registration must not retain its runtime"
    );
}
