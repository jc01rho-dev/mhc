//! Port of senpi `test/suite/regressions/4177-webfetch-failed-sources.test.ts` (senpi#7359): a blocked,
//! bot-challenged, failed or empty fetch is reported as a failed source with its HTTP status instead of the
//! challenge page coming back as content.
//!
//! The fork's webfetch has no browser renderer (upstream's `readRendered` / `looksLikeAppShell` path), so the
//! rendered-read cases have no counterpart here; the static-response cases port one for one. Each case drives the
//! registered native executor over a real local listener, as `tests/reader_mode.rs` does.

use maho_tools::definition::{ToolCall, ToolContent, ToolError};

const CHALLENGE: &str = "<!doctype html><html><head><title>Just a moment...</title></head><body><main><h1>Just a moment...</h1><p>Checking your browser before accessing the source.</p><div class=\"cf-challenge\">Verify you are human</div></main></body></html>";
const ARTICLE: &str = "<!doctype html><html><head><title>How CAPTCHAs work</title></head><body><article><h1>How CAPTCHAs work</h1><p>A CAPTCHA asks you to verify you are human, for example with a g-recaptcha widget, before a form is accepted. Sites use them against automated sign-ups.</p></article></body></html>";

// Ordinary short HTTP 200 pages that carry a challenge vendor's passive script or a form CAPTCHA widget: none of
// them is an interstitial.
const PASSIVE_CLOUDFLARE: &str = "<!doctype html><html><head><title>Status</title><script>(function(){var s=document.createElement('script');s.src='/cdn-cgi/challenge-platform/scripts/jsd/main.js';document.head.appendChild(s)})()</script></head><body><h1>All systems operational</h1><p>Every service answered its last health check.</p></body></html>";
const PASSIVE_DATADOME: &str = "<!doctype html><html><head><title>Pricing</title><script src=\"https://js.datadome.co/tags.js\" async></script></head><body><h1>Pricing</h1><p>The team plan costs ten dollars a seat each month.</p></body></html>";
const LOGIN_FORM: &str = "<!doctype html><html><head><title>Sign in</title></head><body><h1>Sign in to your account</h1><form><input name=\"email\"><div class=\"g-recaptcha\" data-sitekey=\"site\"></div><div class=\"h-captcha\" data-sitekey=\"site\"></div><button>Sign in</button></form></body></html>";

/// Serves one page on a fresh listener while the tool fetches it; returns the tool's text or its failure.
async fn fetch(
    status: u16,
    body: &'static str,
    content_type: &'static str,
    format: &str,
) -> Result<String, ToolError> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let url = format!("http://{}/source", listener.local_addr().expect("address"));
    let server = async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut buffer = [0u8; 4096];
        let mut request = Vec::new();
        loop {
            let read = socket.read(&mut buffer).await.expect("read");
            assert!(read > 0, "request closed before its head");
            request.extend_from_slice(&buffer[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let response = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.expect("write");
    };
    let client = async {
        (maho_ext_webfetch::webfetch::tool::create_webfetch_tool().execute)(ToolCall {
            id: "tool",
            params: serde_json::json!({"url": url, "format": format, "timeout": 5}),
            signal: Default::default(),
            on_update: None,
            context: None,
        })
        .await
        .map(|result| {
            let ToolContent::Text { text, .. } = &result.content[0] else {
                panic!("expected text content")
            };
            text.clone()
        })
    };
    let ((), result) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(server, client)
    })
    .await
    .expect("bounded fetch");
    result
}

async fn denial(
    status: u16,
    body: &'static str,
    content_type: &'static str,
    format: &str,
) -> String {
    fetch(status, body, content_type, format)
        .await
        .expect_err("the source is refused")
        .to_string()
}

#[tokio::test]
async fn an_http_challenge_in_any_format_is_a_failed_source() {
    for (status, format, reason) in [
        (403, "markdown", "HTTP 403, bot challenge"),
        (429, "text", "HTTP 429, bot challenge"),
        (200, "html", "HTTP 200, bot challenge"),
    ] {
        let message = denial(status, CHALLENGE, "text/html", format).await;
        assert!(
            message.contains(&format!("was not retrieved: {reason}.")),
            "{status} {format}: {message}"
        );
        assert!(message.contains("not source content"), "{message}");
    }
}

#[tokio::test]
async fn a_plain_403_without_a_challenge_is_denied() {
    let message = denial(403, "Forbidden", "text/plain", "text").await;
    assert!(
        message.contains("was not retrieved: HTTP 403, access denied."),
        "{message}"
    );
}

#[tokio::test]
async fn a_plain_429_is_rate_limited() {
    let message = denial(429, "slow down", "text/plain", "text").await;
    assert!(message.contains("HTTP 429, rate limited"), "{message}");
}

#[tokio::test]
async fn an_empty_http_200_response_is_unreadable() {
    let message = denial(200, "", "text/plain", "text").await;
    assert!(
        message.contains("was not retrieved: HTTP 200, no readable content."),
        "{message}"
    );
}

#[tokio::test]
async fn passive_challenge_vendors_on_a_short_200_page_are_source_content() {
    for (body, expected) in [
        (PASSIVE_CLOUDFLARE, "All systems operational"),
        (PASSIVE_DATADOME, "ten dollars a seat"),
        (LOGIN_FORM, "Sign in to your account"),
    ] {
        let text = fetch(200, body, "text/html", "markdown")
            .await
            .expect("source content");
        assert!(text.contains(expected), "{text}");
    }
}

#[tokio::test]
async fn a_refused_response_whose_only_challenge_sign_is_a_passive_tag_is_still_denied() {
    let message = denial(403, PASSIVE_DATADOME, "text/html", "markdown").await;
    assert!(message.contains("HTTP 403, bot challenge"), "{message}");
}

#[tokio::test]
async fn an_ordinary_article_about_captchas_is_source_content() {
    let text = fetch(200, ARTICLE, "text/html", "markdown")
        .await
        .expect("source content");
    assert!(text.contains("# How CAPTCHAs work"), "{text}");
}
