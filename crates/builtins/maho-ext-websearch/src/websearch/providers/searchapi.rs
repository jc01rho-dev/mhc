//! Port of senpi `websearch/websearch/providers/searchapi.ts`.
use crate::websearch::provider_endpoints::{SearchProvider, provider_url};
use crate::websearch::providers::shared::{
    BuildContext, BuiltSearchRequest, SearchResultItem, append_domain_filters, clamp, clean_text,
    collect, http_url, result,
};
use serde_json::Value;
use std::collections::BTreeMap;

/// Google serves up to ten organic results per page and has no page-size parameter, so `num` is never sent.
pub const PAGE_RESULTS: f64 = 10.;
/// A search with no hits is HTTP 200 with this `error` and no `organic_results`; it is an empty answer, not a failure.
const NO_RESULTS_ERROR: &str = "didn't return any results";

fn result_count(max_results: f64) -> f64 {
    clamp(max_results, 1., 20.)
}

fn search_api_request(
    base_url: Option<&str>,
    api_key: Option<&str>,
    query: &str,
    page: usize,
) -> Result<BuiltSearchRequest, url::ParseError> {
    let mut url = url::Url::parse(provider_url(SearchProvider::Searchapi, base_url))?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("engine", "google");
        pairs.append_pair("q", query);
        if page > 1 {
            pairs.append_pair("page", &page.to_string());
        }
    }
    Ok(BuiltSearchRequest {
        form: None,
        url: url.into(),
        method: "GET",
        headers: BTreeMap::from([
            ("Accept".into(), "application/json".into()),
            (
                "Authorization".into(),
                format!("Bearer {}", api_key.unwrap_or_default()),
            ),
        ]),
        body: None,
    })
}

pub fn build_request(ctx: &BuildContext<'_>) -> Result<BuiltSearchRequest, url::ParseError> {
    let query = append_domain_filters(ctx.query, ctx.allowed_domains, ctx.blocked_domains);
    search_api_request(ctx.base_url, ctx.api_key, &query, 1)
}

/// `parseBody`: Google's no-results answer is an empty result, not an error, so its `error` is dropped.
pub fn parse_body(body_text: &str) -> Value {
    let Ok(parsed) = serde_json::from_str::<Value>(body_text) else {
        return Value::Object(Default::default());
    };
    if !parsed.is_object() {
        return Value::Object(Default::default());
    }
    let is_no_results = parsed
        .get("error")
        .and_then(Value::as_str)
        .is_some_and(|error| error.to_lowercase().contains(NO_RESULTS_ERROR));
    if !is_no_results {
        return parsed;
    }
    let mut rest = parsed;
    if let Some(object) = rest.as_object_mut() {
        object.remove("error");
    }
    rest
}

/// Reports an error the service returned inside a successful response (`responseError`).
pub fn response_error(data: &Value) -> Option<String> {
    let error = data
        .get("error")
        .and_then(Value::as_str)
        .filter(|error| !error.is_empty())?;
    Some(format!("SearchApi reported an error: {error}"))
}

pub fn normalize_response(data: &Value) -> Vec<SearchResultItem> {
    let items = data["organic_results"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    collect(items.iter().map(|item| {
        let url = http_url(item.get("link").and_then(Value::as_str))?;
        // Many links are google.com/goto redirects that open the real page; `domain` (or the
        // publisher name in `source`) names the site behind them.
        let domain = non_empty(item.get("domain"));
        let source = non_empty(item.get("source"));
        let site = domain.or(source);
        let title = non_empty(item.get("title")).unwrap_or(url.as_str());
        let mut normalized = result(
            Some(title),
            Some(url.as_str()),
            clean_text(item.get("snippet").and_then(Value::as_str)).as_deref(),
            site,
            None,
        )?;
        if is_google_redirect(&url) {
            normalized.filter_host = filter_host(domain);
        }
        Some(normalized)
    }))
}

/// A provider field as a trimmed non-empty string.
fn non_empty(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// Whether `url` is a Google redirect whose `domain` field names the real destination. A direct
/// link keeps its own host, so a spoofed `domain` cannot stand in for it during filtering.
fn is_google_redirect(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let google_host =
        host == "google.com" || host.ends_with(".google.com") || host.starts_with("www.google.");
    google_host && matches!(parsed.path(), "/goto" | "/url")
}

/// The provider's `domain` field is the destination behind a goto link; accept it only when it is
/// a bare hostname so a display name or a path cannot stand in for a domain filter.
fn filter_host(domain: Option<&str>) -> Option<String> {
    let domain = domain?.trim();
    if domain.is_empty() || domain.contains(['/', ':', '?', '#', '@', ' ', '\t', '\n', '\r']) {
        return None;
    }
    url::Url::parse(&format!("https://{domain}/"))
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::String(value) => !value.is_empty(),
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.),
        _ => false,
    }
}

/// `nextPage`: Google returns up to ten results a page and takes no page size, so a count above ten reads
/// page 2, capped at 20; an empty page or a missing next link stops.
pub fn next_page(
    ctx: &BuildContext<'_>,
    payload: &Value,
    page_index: usize,
) -> Option<BuiltSearchRequest> {
    if ((page_index + 1) as f64) * PAGE_RESULTS >= result_count(ctx.max_results) {
        return None;
    }
    if payload["organic_results"]
        .as_array()
        .is_none_or(|rows| rows.is_empty())
    {
        return None;
    }
    if !payload
        .get("pagination")
        .and_then(|pagination| pagination.get("next"))
        .is_some_and(is_truthy)
    {
        return None;
    }
    let query = append_domain_filters(ctx.query, ctx.allowed_domains, ctx.blocked_domains);
    search_api_request(ctx.base_url, ctx.api_key, &query, page_index + 2).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ctx<'a>(
        allowed: Option<&'a [String]>,
        blocked: Option<&'a [String]>,
        max: f64,
    ) -> BuildContext<'a> {
        BuildContext {
            query: "current docs",
            max_results: max,
            api_key: Some("sa-test"),
            base_url: None,
            allowed_domains: allowed,
            blocked_domains: blocked,
        }
    }

    fn query_of(request: &BuiltSearchRequest, key: &str) -> Option<String> {
        url::Url::parse(&request.url)
            .ok()?
            .query_pairs()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.into_owned())
    }

    #[test]
    fn sends_a_keyed_get_with_engine_google_and_the_query_and_no_page_size() {
        let request = build_request(&ctx(None, None, 5.0)).unwrap();
        let url = url::Url::parse(&request.url).unwrap();
        assert_eq!(
            format!("{}{}", url.origin().ascii_serialization(), url.path()),
            "https://www.searchapi.io/api/v1/search"
        );
        assert_eq!(url.query(), Some("engine=google&q=current+docs"));
        assert_eq!(request.method, "GET");
        assert_eq!(request.headers["Authorization"], "Bearer sa-test");
        assert_eq!(request.headers["Accept"], "application/json");
        assert!(request.body.is_none());
        assert!(request.form.is_none());
    }

    #[test]
    fn turns_domain_filters_into_site_terms_in_the_query() {
        let allowed = vec!["docs.example.com".to_string()];
        let request = build_request(&ctx(Some(&allowed), None, 5.0)).unwrap();
        assert_eq!(
            query_of(&request, "q").as_deref(),
            Some("current docs site:docs.example.com")
        );
        let blocked = vec!["spam.example.com".to_string()];
        let request = build_request(&ctx(None, Some(&blocked), 5.0)).unwrap();
        assert_eq!(
            query_of(&request, "q").as_deref(),
            Some("current docs -site:spam.example.com")
        );
    }

    #[test]
    fn honors_a_base_url_override() {
        let mut context = ctx(None, None, 5.0);
        context.base_url = Some("https://search-gateway.example.com/search");
        let request = build_request(&context).unwrap();
        let url = url::Url::parse(&request.url).unwrap();
        assert_eq!(
            format!("{}{}", url.origin().ascii_serialization(), url.path()),
            "https://search-gateway.example.com/search"
        );
    }

    #[test]
    fn normalizes_organic_results_keeps_goto_links_and_drops_link_less_entries() {
        let results = normalize_response(&json!({"organic_results": [
            {
                "title": "Docs",
                "link": "https://docs.example.com/page",
                "snippet": "  SearchApi   snippet  ",
                "domain": "docs.example.com"
            },
            {
                "title": "Thread",
                "link": "https://www.google.com/goto?url=CAESabc",
                "snippet": "A thread",
                "source": "Reddit · r/typescript"
            },
            {"title": "No link"},
            {"title": "Not http", "link": "ftp://files.example.com/a"}
        ]}));
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "Docs");
        assert_eq!(results[0].url, "https://docs.example.com/page");
        assert_eq!(results[0].snippet.as_deref(), Some("SearchApi snippet"));
        assert_eq!(results[0].source.as_deref(), Some("docs.example.com"));
        assert_eq!(results[0].filter_host, None);
        assert_eq!(results[1].title, "Thread");
        assert_eq!(results[1].url, "https://www.google.com/goto?url=CAESabc");
        assert_eq!(results[1].snippet.as_deref(), Some("A thread"));
        assert_eq!(results[1].source.as_deref(), Some("Reddit · r/typescript"));
        assert_eq!(results[1].filter_host, None);
    }

    #[test]
    fn sets_filter_host_only_for_google_redirects_and_skips_empty_fields() {
        let results = normalize_response(&json!({"organic_results": [
            {
                "title": "Docs",
                "link": "https://www.google.com/goto?url=CAESdocs",
                "domain": "docs.example.com"
            },
            {
                "title": "Spoof",
                "link": "https://evil.example/page",
                "domain": "allowed.example"
            },
            {
                "title": "Empty domain",
                "link": "https://empty.example/page",
                "domain": "",
                "source": "Reddit"
            },
            {
                "title": "",
                "link": "https://untitled.example/page",
                "domain": "untitled.example"
            }
        ]}));
        assert_eq!(results.len(), 4);
        assert_eq!(results[0].filter_host.as_deref(), Some("docs.example.com"));
        assert_eq!(results[1].filter_host, None);
        assert_eq!(results[2].source.as_deref(), Some("Reddit"));
        assert_eq!(results[3].title, "https://untitled.example/page");
    }

    #[test]
    fn treats_googles_no_results_answer_as_an_empty_result_not_a_failure() {
        let payload = parse_body(
            r#"{"search_metadata":{"status":"Success"},"error":"Google didn't return any results."}"#,
        );
        assert!(payload.get("error").is_none());
        assert_eq!(payload["search_metadata"]["status"], "Success");
        let other = parse_body(r#"{"error":"Engine timed out, please retry."}"#);
        assert_eq!(other["error"], "Engine timed out, please retry.");
        assert_eq!(parse_body("not json"), json!({}));
        assert_eq!(parse_body("[1,2]"), json!({}));
    }

    #[test]
    fn response_error_names_searchapi() {
        assert_eq!(
            response_error(&json!({"error": "Engine timed out, please retry."})).as_deref(),
            Some("SearchApi reported an error: Engine timed out, please retry.")
        );
        assert_eq!(response_error(&json!({"error": ""})), None);
        assert_eq!(response_error(&json!({})), None);
    }

    fn full_page() -> Value {
        json!({
            "organic_results": vec![json!({"link": "https://example.com/1/0"}); 10],
            "pagination": {"current": 1, "next": "https://www.google.com/search?start=10"}
        })
    }

    #[test]
    fn reads_page_two_only_while_the_count_allows_and_google_has_a_next_page() {
        let fifteen = ctx(None, None, 15.0);
        let page = full_page();
        let next = next_page(&fifteen, &page, 0).expect("page 2");
        assert_eq!(
            url::Url::parse(&next.url).unwrap().query(),
            Some("engine=google&q=current+docs&page=2")
        );
        assert!(
            next_page(&fifteen, &page, 1).is_none(),
            "a count of fifteen stops after two pages"
        );
        let fifty = ctx(None, None, 50.0);
        assert!(next_page(&fifty, &page, 0).is_some());
        assert!(next_page(&fifty, &page, 1).is_none(), "capped at 20");
        let ten = ctx(None, None, 10.0);
        assert!(
            next_page(&ten, &page, 0).is_none(),
            "a count of ten is one page"
        );
        let empty = json!({"organic_results": [], "pagination": {"next": "https://x"}});
        assert!(next_page(&fifty, &empty, 0).is_none());
        let no_next = json!({
            "organic_results": vec![json!({"link": "https://example.com/1/0"}); 10],
            "pagination": {"current": 1}
        });
        assert!(next_page(&fifty, &no_next, 0).is_none());
    }
}
