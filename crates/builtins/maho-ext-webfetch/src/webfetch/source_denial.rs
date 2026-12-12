//! Port of senpi `webfetch/source-denial.ts` (senpi#7359): a fetch that was refused, challenged, failed or
//! returned nothing is reported as a failed source instead of being handed back as page content.
//!
//! Markup only a bot-challenge interstitial carries (Cloudflare's challenge page, PerimeterX, DataDome's
//! captcha delivery) and the titles such pages use. Either counts only on a short page, so an article that
//! discusses CAPTCHAs stays source content. Cloudflare's passive detection script
//! (`challenge-platform/scripts/jsd`) is not the interstitial, which loads `challenge-platform/.../orchestrate/chl_page`.

use std::sync::LazyLock;

use super::errors::WebfetchError;

static CHALLENGE_MARKUP: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r#"(?i)cf-challenge|challenge-platform/[^"'\s]*orchestrate/chl_page|__cf_chl_|cf_chl_opt|px-captcha|captcha-delivery\.com"#,
    )
    .expect("literal pattern")
});

/// Markup an ordinary page carries too (a form CAPTCHA widget on a sign-in page, DataDome's passive tag): a
/// challenge sign only on a response the server refused.
static REFUSED_CHALLENGE_MARKUP: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)g-recaptcha|h-captcha|datadome").expect("literal pattern")
});

static CHALLENGE_TITLE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)<title[^>]*>\s*(?:just a moment|attention required|access denied|verify you are human|are you a robot|security check)",
    )
    .expect("literal pattern")
});

/// The page with its scripts, styles and tags removed.
static VISIBLE_TEXT: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)<script[^>]*>[\s\S]*?</script>|<style[^>]*>[\s\S]*?</style>|<[^>]+>")
        .expect("literal pattern")
});

const MAX_CHALLENGE_TEXT_CHARS: usize = 2000;
const MAX_EXCERPT_CHARS: usize = 400;

/// What one fetch produced, as the denial check reads it.
pub struct FetchedSource<'a> {
    pub url: &'a str,
    pub final_url: &'a str,
    pub status: u16,
    pub raw: &'a str,
    pub is_html: bool,
    pub text: &'a str,
    pub empty_explained: bool,
}

/// Fails the fetch when the response is not source content (senpi `assertSourceRetrieved`).
pub fn assert_source_retrieved(source: &FetchedSource<'_>) -> Result<(), WebfetchError> {
    let Some(reason) = denial_reason(source) else {
        return Ok(());
    };
    let where_ = if source.final_url == source.url {
        source.url.to_owned()
    } else {
        format!("{} (final URL {})", source.url, source.final_url)
    };
    let collapsed = visible_text(source)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let excerpt = collapsed
        .chars()
        .take(MAX_EXCERPT_CHARS)
        .collect::<String>();
    let mut lines = vec![
        format!("Failed source: {where_} was not retrieved: {reason}."),
        "The response is not source content: do not cite or summarize it as fetched, and tell the user this source could not be read.".to_owned(),
    ];
    if !excerpt.is_empty() {
        // JSON escaping, as upstream's `JSON.stringify(excerpt)`.
        let quoted = serde_json::to_string(&excerpt).unwrap_or_else(|_| format!("\"{excerpt}\""));
        lines.push(format!(
            "Diagnostic excerpt of the response (not source content): {quoted}"
        ));
    }
    Err(WebfetchError::SourceDenied(lines.join("\n")))
}

fn denial_reason(source: &FetchedSource<'_>) -> Option<String> {
    let visible = visible_text(source);
    // Upstream compares `visible.length`, a JS UTF-16 length, against a 2000-unit page cap.
    let challenge = source.is_html
        && visible.encode_utf16().count() <= MAX_CHALLENGE_TEXT_CHARS
        && (CHALLENGE_MARKUP.is_match(source.raw)
            || CHALLENGE_TITLE.is_match(source.raw)
            || (source.status >= 400 && REFUSED_CHALLENGE_MARKUP.is_match(source.raw)));
    if challenge {
        return Some(format!("HTTP {}, bot challenge", source.status));
    }
    if source.status == 429 {
        return Some("HTTP 429, rate limited".into());
    }
    if source.status == 401 || source.status == 403 {
        return Some(format!("HTTP {}, access denied", source.status));
    }
    if source.status >= 400 {
        return Some(format!("HTTP {}, request failed", source.status));
    }
    if visible.trim().is_empty() && !source.empty_explained {
        return Some(format!("HTTP {}, no readable content", source.status));
    }
    None
}

fn visible_text<'a>(source: &FetchedSource<'a>) -> std::borrow::Cow<'a, str> {
    if !source.is_html || source.text != source.raw {
        return std::borrow::Cow::Borrowed(source.text);
    }
    VISIBLE_TEXT.replace_all(source.raw, " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHALLENGE: &str = "<!doctype html><html><head><title>Just a moment...</title></head><body><main><h1>Just a moment...</h1><p>Checking your browser before accessing the source.</p><div class=\"cf-challenge\">Verify you are human</div></main></body></html>";

    fn source<'a>(status: u16, raw: &'a str, is_html: bool, text: &'a str) -> FetchedSource<'a> {
        FetchedSource {
            url: "https://example.test/source",
            final_url: "https://example.test/source",
            status,
            raw,
            is_html,
            text,
            empty_explained: false,
        }
    }

    fn denial(status: u16, raw: &str, is_html: bool, text: &str) -> Option<String> {
        denial_reason(&source(status, raw, is_html, text))
    }

    #[test]
    fn a_refused_challenge_is_a_bot_challenge() {
        for status in [403, 429, 200] {
            assert_eq!(
                denial(status, CHALLENGE, true, CHALLENGE),
                Some(format!("HTTP {status}, bot challenge"))
            );
        }
    }

    #[test]
    fn plain_refusals_name_their_status() {
        assert_eq!(
            denial(403, "Forbidden", false, "Forbidden"),
            Some("HTTP 403, access denied".into())
        );
        assert_eq!(
            denial(401, "Unauthorized", false, "Unauthorized"),
            Some("HTTP 401, access denied".into())
        );
        assert_eq!(
            denial(404, "Not Found", false, "Not Found"),
            Some("HTTP 404, request failed".into())
        );
        assert_eq!(
            denial(500, "boom", false, "boom"),
            Some("HTTP 500, request failed".into())
        );
        assert_eq!(denial(200, "hello", false, "hello"), None);
    }

    #[test]
    fn an_empty_response_is_unreadable_unless_a_render_explains_it() {
        assert_eq!(
            denial(200, "", false, ""),
            Some("HTTP 200, no readable content".into())
        );
        let explained = FetchedSource {
            empty_explained: true,
            ..source(200, "", false, "")
        };
        assert_eq!(denial_reason(&explained), None);
    }

    #[test]
    fn passive_challenge_vendors_on_a_200_page_stay_source_content() {
        let passive_cloudflare = "<html><head><title>Status</title><script>s.src='/cdn-cgi/challenge-platform/scripts/jsd/main.js'</script></head><body><h1>All systems operational</h1></body></html>";
        assert_eq!(
            denial(200, passive_cloudflare, true, passive_cloudflare),
            None
        );
        let passive_datadome = "<html><head><title>Pricing</title><script src=\"https://js.datadome.co/tags.js\"></script></head><body><h1>Pricing</h1></body></html>";
        assert_eq!(denial(200, passive_datadome, true, passive_datadome), None);
        let form_captcha = "<html><head><title>Sign in</title></head><body><form><div class=\"g-recaptcha\"></div><div class=\"h-captcha\"></div></form></body></html>";
        assert_eq!(denial(200, form_captcha, true, form_captcha), None);
    }

    #[test]
    fn a_refused_page_whose_only_challenge_sign_is_a_passive_tag_is_still_denied() {
        let passive_datadome =
            "<html><body><script src=\"https://js.datadome.co/tags.js\"></script></body></html>";
        assert_eq!(
            denial(403, passive_datadome, true, passive_datadome),
            Some("HTTP 403, bot challenge".into())
        );
    }

    #[test]
    fn a_long_article_about_captchas_is_source_content() {
        let paragraph = "<p>A CAPTCHA asks you to verify you are human, for example with a g-recaptcha widget, before a form is accepted.</p>";
        let article = format!(
            "<html><head><title>How CAPTCHAs work</title></head><body><article>{}</article></body></html>",
            paragraph.repeat(30)
        );
        assert_eq!(denial(200, &article, true, &article), None);
    }

    #[test]
    fn the_failure_names_the_url_the_reason_and_a_bounded_excerpt() {
        let error = assert_source_retrieved(&source(403, "Forbidden", false, "Forbidden"))
            .expect_err("denied");
        let message = error.to_string();
        assert!(
            message.starts_with(
                "Failed source: https://example.test/source was not retrieved: HTTP 403, access denied."
            ),
            "{message}"
        );
        assert!(message.contains("not source content"), "{message}");
        assert!(
            message
                .contains("Diagnostic excerpt of the response (not source content): \"Forbidden\""),
            "{message}"
        );
    }

    #[test]
    fn a_redirect_names_the_final_url() {
        let redirected = FetchedSource {
            final_url: "https://example.test/final",
            ..source(404, "gone", false, "gone")
        };
        let message = assert_source_retrieved(&redirected)
            .expect_err("denied")
            .to_string();
        assert!(
            message.contains(
                "Failed source: https://example.test/source (final URL https://example.test/final) was not retrieved"
            ),
            "{message}"
        );
    }

    #[test]
    fn the_excerpt_is_collapsed_and_bounded() {
        let long = "x ".repeat(1000);
        let message = assert_source_retrieved(&source(500, &long, false, &long))
            .expect_err("denied")
            .to_string();
        let excerpt_line = message
            .lines()
            .find(|line| line.starts_with("Diagnostic excerpt"))
            .expect("excerpt line");
        let quoted = excerpt_line
            .split_once(": ")
            .expect("excerpt value")
            .1
            .trim_matches('"');
        assert_eq!(quoted.chars().count(), MAX_EXCERPT_CHARS);
        assert!(!quoted.contains("  "), "the excerpt is collapsed");
    }
}
