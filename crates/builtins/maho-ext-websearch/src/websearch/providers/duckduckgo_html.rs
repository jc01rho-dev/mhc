use super::shared::{
    BuildContext, BuiltSearchRequest, FetchedPage, SearchResultItem, append_domain_filters,
    browser_headers, clean_text, collect, external_result_url, result,
};
use crate::websearch::html_document::{
    Document, parse_html_document, query_selector, text_content,
};
use crate::websearch::provider_endpoints::{SearchProvider, provider_url};
use std::collections::BTreeMap;
const DUCKDUCKGO_HOME_URL: &str = "https://html.duckduckgo.com/";

/// The no-JS frontend is a POST form; sending it the way its own form does keeps the request browser-shaped.
pub fn build_request(ctx: &BuildContext<'_>) -> Result<BuiltSearchRequest, url::ParseError> {
    let query = append_domain_filters(ctx.query, ctx.allowed_domains, ctx.blocked_domains);
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("q", &query)
        .append_pair("kl", "us-en")
        .append_pair("b", "")
        .finish();
    Ok(BuiltSearchRequest {
        form: Some(form),
        url: provider_url(SearchProvider::DuckduckgoHtml, ctx.base_url).into(),
        method: "POST",
        headers: browser_headers(
            Some(DUCKDUCKGO_HOME_URL),
            BTreeMap::from([(
                "Content-Type".into(),
                "application/x-www-form-urlencoded".into(),
            )]),
        ),
        body: None,
    })
}
/// DuckDuckGo answers throttled clients with an "anomaly" page instead of results, with status 200 or 202,
/// so the body is the only reliable signal.
pub fn detect_challenge(page: &FetchedPage) -> Option<&'static str> {
    (page.body.contains("anomaly-modal") || page.body.contains("anomaly.js"))
        .then_some("anomaly page")
}
/// A result links through DuckDuckGo's own redirect, which carries the page's address in `uddg`.
fn result_url(href: Option<&str>) -> Option<String> {
    let url = url::Url::parse(DUCKDUCKGO_HOME_URL)
        .ok()?
        .join(href?)
        .ok()?;
    let target = url
        .query_pairs()
        .find(|(key, _)| key == "uddg")
        .map(|(_, value)| value.into_owned());
    external_result_url(
        Some(target.as_deref().unwrap_or(url.as_str())),
        DUCKDUCKGO_HOME_URL,
        &["duckduckgo.com"],
    )
}

/// Each result is read from its own row: one without a snippet must not take the next one's.
pub fn normalize_html(html: &str) -> Vec<SearchResultItem> {
    normalize_document(&parse_html_document(html))
}

/// Normalizes a results document the caller already parsed.
pub fn normalize_document(document: &Document) -> Vec<SearchResultItem> {
    let rows = document.select(".result__body");
    collect(rows.nodes().iter().map(|row| {
        let link = query_selector(row, "a.result__a");
        let url = result_url(link.as_ref().and_then(|link| link.attr("href")).as_deref());
        let snippet = query_selector(row, "a.result__snippet");
        result(
            clean_text(text_content(link.as_ref()).as_deref()).as_deref(),
            url.as_deref(),
            clean_text(text_content(snippet.as_ref()).as_deref()).as_deref(),
            None,
            None,
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;
    fn row(href: &str, title: &str, snippet: &str) -> String {
        format!(
            r#"<div class="result__body"><a class="result__a" href="{href}">{title}</a>{snippet}</div>"#
        )
    }
    #[test]
    fn redirect_entities_and_snippet() {
        let results = normalize_html(&row(
            "//duckduckgo.com/l/?uddg=https%3A%2F%2Fa.test%2Fpage",
            "A &amp; <b>B</b>",
            r#"<a class="result__snippet">two   words</a>"#,
        ));
        assert_eq!(results[0].title, "A & B");
        assert_eq!(results[0].url, "https://a.test/page");
        assert_eq!(results[0].snippet.as_deref(), Some("two words"));
    }
    #[test]
    fn a_result_without_a_snippet_does_not_take_the_next_one() {
        let results = normalize_html(&format!(
            "{}{}",
            row("https://a.test/", "First", ""),
            row(
                "https://b.test/",
                "Second",
                r#"<a class="result__snippet">about the second</a>"#
            ),
        ));
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].snippet, None);
        assert_eq!(results[1].snippet.as_deref(), Some("about the second"));
    }
    #[test]
    fn keeps_only_web_links_to_other_sites() {
        let html = [
            "https://docs.example/a",
            "data:text/plain,a",
            "file:///tmp/a",
            "https://duckduckgo.com/y.js?ad=1",
        ]
        .map(|target| {
            let target: String = url::form_urlencoded::byte_serialize(target.as_bytes()).collect();
            row(
                &format!("//duckduckgo.com/l/?uddg={target}"),
                "Title",
                r#"<a class="result__snippet">Text</a>"#,
            )
        })
        .concat()
            + &row("/relative", "Title", "");
        let urls: Vec<_> = normalize_html(&html)
            .into_iter()
            .map(|item| item.url)
            .collect();
        assert_eq!(urls, ["https://docs.example/a"]);
    }
    fn page(body: &str, status: u16) -> FetchedPage {
        FetchedPage {
            status,
            url: "https://engine.example/search".into(),
            body: body.into(),
        }
    }
    #[test]
    fn posts_the_no_js_search_form_with_browser_navigation_headers() {
        let allowed = vec!["docs.example".into()];
        let built = build_request(&BuildContext {
            query: "typescript satisfies operator",
            max_results: 10.,
            api_key: None,
            base_url: None,
            allowed_domains: Some(&allowed),
            blocked_domains: None,
        })
        .unwrap();
        assert_eq!(built.url, "https://html.duckduckgo.com/html/");
        assert_eq!(built.method, "POST");
        assert!(built.body.is_none());
        assert_eq!(
            built.headers["Content-Type"],
            "application/x-www-form-urlencoded"
        );
        assert!(built.headers["User-Agent"].contains("Chrome/"));
        assert_eq!(built.headers["Sec-Fetch-Mode"], "navigate");
        let form = built.form.expect("form body");
        assert_eq!(
            url::form_urlencoded::parse(form.as_bytes())
                .find(|(key, _)| key == "q")
                .map(|(_, value)| value.into_owned())
                .as_deref(),
            Some("typescript satisfies operator site:docs.example")
        );
    }
    #[test]
    fn normalizes_the_recorded_results_page_and_decodes_numeric_references() {
        let results = normalize_html(include_str!(
            "../../../tests/fixtures/websearch/duckduckgo-results.html"
        ));
        assert_eq!(results.len(), 3);
        assert_eq!(
            results[0].url,
            "https://www.typescriptlang.org/docs/handbook/release-notes/typescript-4-9.html"
        );
        assert_eq!(results[0].title, "Documentation - TypeScript 4.9");
        assert!(
            results[0]
                .snippet
                .as_deref()
                .unwrap_or_default()
                .contains("satisfies")
        );
        assert!(
            results[1]
                .snippet
                .as_deref()
                .unwrap_or_default()
                .contains("TypeScript's new `satisfies` operator")
        );
        let reference = Regex::new(r"(?i)&#x?[0-9a-f]+;").unwrap();
        for item in &results {
            assert!(!item.url.contains("duckduckgo.com"));
            assert!(!reference.is_match(&format!(
                "{} {}",
                item.title,
                item.snippet.as_deref().unwrap_or_default()
            )));
        }
    }
    #[test]
    fn reports_the_recorded_anomaly_page_as_a_challenge() {
        assert_eq!(
            detect_challenge(&page(
                include_str!("../../../tests/fixtures/websearch/duckduckgo-anomaly.html"),
                202
            )),
            Some("anomaly page")
        );
        assert_eq!(
            detect_challenge(&page(
                include_str!("../../../tests/fixtures/websearch/duckduckgo-results.html"),
                200
            )),
            None
        );
    }
}
