use maho_ext_mcp::auth::{callback::*, oauth_errors::OAuthFailureKind};
use std::{sync::Arc, time::Duration};
fn options() -> CallbackServerOptions {
    CallbackServerOptions {
        server_name: "s".into(),
        port: None,
        host: None,
        path: None,
        timeout: Some(Duration::from_secs(5)),
        validate_state: Arc::new(|state| state == Some("good")),
    }
}
#[tokio::test]
async fn valid_redirect_delivers_code_and_closes_listener() {
    let mut channel = open_callback_channel(options(), None).await.unwrap();
    let port = url::Url::parse(&channel.redirect_url)
        .unwrap()
        .port()
        .unwrap();
    let response = reqwest::get(format!("{}?code=abc123&state=good", channel.redirect_url))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        channel.wait_for_code().await.unwrap(),
        CallbackResult {
            code: "abc123".into(),
            state: Some("good".into()),
            iss: None
        }
    );
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err()
    );
}
/// senpi#7859: an answer with no state is not this sign-in's, whatever the validator says; it is discarded with a
/// 400 and this sign-in keeps waiting for the answer that carries its own state.
#[tokio::test]
async fn missing_state_is_rejected_even_with_permissive_validator() {
    let mut opts = options();
    opts.validate_state = Arc::new(|_| true);
    let mut channel = open_callback_channel(opts, None).await.unwrap();
    assert_eq!(
        reqwest::get(format!("{}?code=abc", channel.redirect_url))
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        reqwest::get(format!("{}?code=own&state=good", channel.redirect_url))
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(channel.wait_for_code().await.unwrap().code, "own");
}
/// senpi#7859: an answer for another sign-in is discarded with a 400, and this sign-in keeps waiting for its own
/// answer instead of failing on the stranger's.
#[tokio::test]
async fn an_answer_for_another_sign_in_is_discarded_and_the_wait_continues() {
    let mut channel = open_callback_channel(options(), None).await.unwrap();
    assert_eq!(
        reqwest::get(format!("{}?code=abc&state=replayed", channel.redirect_url))
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        reqwest::get(format!("{}?code=own&state=good", channel.redirect_url))
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(channel.wait_for_code().await.unwrap().code, "own");
}

/// senpi#7859: a refusal for this sign-in shows the server's own `error` and `error_description` (bounded), not a
/// generic state mismatch.
#[tokio::test]
async fn a_refusal_reports_the_server_reason() {
    let mut channel = open_callback_channel(options(), None).await.unwrap();
    assert_eq!(
        reqwest::get(format!(
            "{}?error=access_denied&error_description=the%20user%20refused&state=good",
            channel.redirect_url
        ))
        .await
        .unwrap()
        .status(),
        400
    );
    let error = channel.wait_for_code().await.unwrap_err();
    assert_eq!(error.oauth_kind, OAuthFailureKind::AuthorizationDenied);
    assert_eq!(error.oauth_error.as_deref(), Some("access_denied"));
    assert_eq!(
        error.oauth_error_description.as_deref(),
        Some("the user refused")
    );
    assert!(error.error.message.contains("access_denied"));
}

/// senpi#7859: an unprintable, oversized description cannot reach the page or the log verbatim.
#[tokio::test]
async fn a_hostile_error_description_is_bounded() {
    let mut channel = open_callback_channel(options(), None).await.unwrap();
    let description = format!("{}%00%1b", "x".repeat(400));
    assert_eq!(
        reqwest::get(format!(
            "{}?error=server_error&error_description={description}&state=good",
            channel.redirect_url
        ))
        .await
        .unwrap()
        .status(),
        400
    );
    let reported = channel
        .wait_for_code()
        .await
        .unwrap_err()
        .oauth_error_description
        .expect("a bounded description");
    assert_eq!(reported.chars().count(), 300);
    assert!(reported.chars().all(|c| (' '..='~').contains(&c)));
}
#[tokio::test]
async fn occupied_fixed_port_fails_before_flow_start() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let mut opts = options();
    opts.port = Some(listener.local_addr().unwrap().port());
    let error = match open_callback_channel(opts, None).await {
        Ok(_) => panic!("busy port accepted"),
        Err(e) => e,
    };
    assert!(error.to_string().contains("already in use"));
}
#[tokio::test(start_paused = true)]
async fn timeout_closes_listener() {
    let mut opts = options();
    opts.timeout = Some(Duration::from_secs(300));
    let mut channel = open_callback_channel(opts, None).await.unwrap();
    assert_eq!(
        channel.wait_for_code().await.unwrap_err().oauth_kind,
        OAuthFailureKind::NeedsAuth
    );
}
#[tokio::test]
async fn override_uses_paste_channel_without_listener() {
    let mut channel = open_callback_channel(options(), Some("https://example.test/callback"))
        .await
        .unwrap();
    assert!(!channel.uses_loopback);
    assert_eq!(
        channel.wait_for_code().await.unwrap_err().oauth_kind,
        OAuthFailureKind::Headless
    );
}
#[tokio::test]
async fn unrelated_path_does_not_complete_callback() {
    let mut channel = open_callback_channel(options(), None).await.unwrap();
    let url = url::Url::parse(&channel.redirect_url).unwrap();
    assert_eq!(
        reqwest::get(url.join("/other").unwrap())
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        reqwest::get(format!("{}?code=abc&state=good", channel.redirect_url))
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(channel.wait_for_code().await.unwrap().code, "abc");
}
#[tokio::test]
async fn callback_server_starts_lazily_and_reuses_its_listener() {
    let mut server = McpOAuthCallbackServer::new(options());
    let url = server.start().await.unwrap();
    assert_eq!(server.start().await.unwrap(), url);
    assert_eq!(
        reqwest::get(format!("{url}?code=lazy&state=good"))
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(server.wait_for_code().await.unwrap().code, "lazy");
    server.close().await;
}
