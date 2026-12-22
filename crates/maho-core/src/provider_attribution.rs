//! Port of senpi packages/coding-agent/src/core/provider-attribution.ts.

use std::collections::BTreeMap;

use maho_ai::model::Model;

use crate::config::app_name;

const OPENROUTER_HOST: &str = "openrouter.ai";
const NVIDIA_NIM_HOST: &str = "integrate.api.nvidia.com";
const CLOUDFLARE_API_HOST: &str = "api.cloudflare.com";
const CLOUDFLARE_AI_GATEWAY_HOST: &str = "gateway.ai.cloudflare.com";
const OPENCODE_HOST: &str = "opencode.ai";

fn host_of(base_url: &str) -> Option<String> {
    let without_scheme = base_url.split("://").nth(1).unwrap_or(base_url);
    let host = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let host = host.rsplit('@').next().unwrap_or(host);
    let host = host.split(':').next().unwrap_or(host);
    if host.is_empty() {
        None
    } else {
        Some(host.to_owned())
    }
}

fn matches_host(base_url: &str, expected_host: &str) -> bool {
    host_of(base_url).as_deref() == Some(expected_host)
}

fn is_openrouter_model(model: &Model) -> bool {
    model.provider == "openrouter" || model.base_url.contains(OPENROUTER_HOST)
}

fn is_nvidia_nim_model(model: &Model) -> bool {
    model.provider == "nvidia" || matches_host(&model.base_url, NVIDIA_NIM_HOST)
}

fn is_cloudflare_model(model: &Model) -> bool {
    model.provider == "cloudflare-workers-ai"
        || model.provider == "cloudflare-ai-gateway"
        || matches_host(&model.base_url, CLOUDFLARE_API_HOST)
        || matches_host(&model.base_url, CLOUDFLARE_AI_GATEWAY_HOST)
}

fn default_attribution_headers(
    model: &Model,
    telemetry_permitted: bool,
) -> Option<BTreeMap<String, String>> {
    // `telemetry_permitted` is the session's attribution decision from `telemetry-consent.ts` (senpi#7446),
    // read per request: the host's own install-telemetry setting still decides for an unanswered caller, and
    // any caller's decline or revoke removes them. (SAFETY-DIVERGENCE: third-party attribution headers default
    // on via install telemetry upstream; mhc defaults off, opt-in. Session affinity headers are kept.)
    if !telemetry_permitted {
        return None;
    }
    let mut headers = BTreeMap::new();
    if is_openrouter_model(model) {
        headers.insert("HTTP-Referer".to_owned(), "https://pi.dev".to_owned());
        headers.insert("X-OpenRouter-Title".to_owned(), app_name());
        headers.insert("X-OpenRouter-Categories".to_owned(), "cli-agent".to_owned());
        return Some(headers);
    }
    if is_nvidia_nim_model(model) {
        headers.insert("X-BILLING-INVOKE-ORIGIN".to_owned(), "Pi".to_owned());
        return Some(headers);
    }
    if is_cloudflare_model(model) {
        headers.insert(
            "User-Agent".to_owned(),
            format!("{}-coding-agent", app_name()),
        );
        return Some(headers);
    }
    None
}

fn session_headers(model: &Model, session_id: Option<&str>) -> Option<BTreeMap<String, String>> {
    if model.provider != "opencode"
        && model.provider != "opencode-go"
        && !matches_host(&model.base_url, OPENCODE_HOST)
    {
        return None;
    }
    // senpi#3406: an OpenCode request without (or with an empty) session id still gets a session
    // header, a fresh random id.
    let session_id = session_id
        .filter(|id| !id.is_empty())
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned);
    let mut headers = BTreeMap::new();
    headers.insert("x-opencode-session".to_owned(), session_id);
    headers.insert("x-opencode-client".to_owned(), "pi".to_owned());
    Some(headers)
}

/// `telemetry_permitted` is the session's attribution decision from `telemetry-consent.ts` (senpi#7446),
/// read per request.
pub fn merge_provider_attribution_headers(
    model: &Model,
    telemetry_permitted: bool,
    session_id: Option<&str>,
    header_sources: &[Option<BTreeMap<String, String>>],
) -> Option<BTreeMap<String, String>> {
    let mut merged = BTreeMap::new();
    if let Some(headers) = session_headers(model, session_id) {
        merged.extend(headers);
    }
    if let Some(headers) = default_attribution_headers(model, telemetry_permitted) {
        merged.extend(headers);
    }
    for headers in header_sources.iter().flatten() {
        merged.extend(headers.clone());
    }
    if merged.is_empty() {
        None
    } else {
        Some(merged)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn model(provider: &str, base_url: &str) -> Model {
        serde_json::from_value(json!({
            "id": "m", "name": "M", "api": "openai-completions", "provider": provider, "baseUrl": base_url,
            "reasoning": false, "input": ["text"],
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": 1000, "maxTokens": 100
        }))
        .expect("model")
    }

    #[test]
    fn the_host_parser_reads_the_hostname() {
        assert_eq!(
            host_of("https://openrouter.ai/api/v1").as_deref(),
            Some("openrouter.ai")
        );
        assert_eq!(host_of("https://user@host:8443/x").as_deref(), Some("host"));
    }

    #[test]
    fn an_openrouter_model_has_no_attribution_headers_by_default() {
        assert!(
            merge_provider_attribution_headers(&model("openrouter", "https://x"), false, None, &[])
                .is_none()
        );
    }

    #[test]
    fn an_openrouter_model_gets_attribution_headers_when_the_session_permits_it() {
        // senpi#7446: any caller's decline or revoke reaches here as `false` already combined with the host's
        // own setting, so the headers come and go with the verdict.
        let headers =
            merge_provider_attribution_headers(&model("openrouter", "https://x"), true, None, &[])
                .expect("headers");
        assert_eq!(
            headers.get("X-OpenRouter-Title").map(String::as_str),
            Some("maho")
        );
    }

    #[test]
    fn an_opencode_session_adds_session_headers() {
        let headers = merge_provider_attribution_headers(
            &model("opencode", "https://x"),
            false,
            Some("s1"),
            &[],
        )
        .expect("headers");
        assert_eq!(
            headers.get("x-opencode-session").map(String::as_str),
            Some("s1")
        );
    }

    #[test]
    fn an_opencode_request_without_a_session_id_gets_a_random_session_header() {
        // senpi#3406: `sessionId || crypto.randomUUID()`.
        for session_id in [None, Some("")] {
            let headers = merge_provider_attribution_headers(
                &model("opencode-go", "https://x"),
                false,
                session_id,
                &[],
            )
            .expect("headers");
            let id = headers.get("x-opencode-session").expect("session header");
            assert!(uuid::Uuid::parse_str(id).is_ok(), "random session id: {id}");
            assert_eq!(
                headers.get("x-opencode-client").map(String::as_str),
                Some("pi")
            );
        }
    }

    #[test]
    fn an_unattributed_model_has_no_headers() {
        assert!(
            merge_provider_attribution_headers(&model("anthropic", "https://x"), true, None, &[])
                .is_none()
        );
    }

    #[test]
    fn caller_headers_are_merged_last() {
        let mut extra = BTreeMap::new();
        extra.insert("X-Extra".to_owned(), "1".to_owned());
        extra.insert("X-OpenRouter-Title".to_owned(), "custom".to_owned());
        let headers = merge_provider_attribution_headers(
            &model("openrouter", "https://x"),
            true,
            None,
            &[Some(extra)],
        )
        .expect("headers");
        assert_eq!(headers.get("X-Extra").map(String::as_str), Some("1"));
        assert_eq!(
            headers.get("X-OpenRouter-Title").map(String::as_str),
            Some("custom")
        );
    }
}
