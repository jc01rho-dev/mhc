use super::error::OAuthError;

pub fn parse_oauth_url(
    value: &str,
    field: &'static str,
    allow_loopback_http: bool,
) -> Result<url::Url, OAuthError> {
    let parsed =
        url::Url::parse(value).map_err(|source| OAuthError::InvalidUrl { field, source })?;
    let loopback = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if parsed.scheme() != "https" && !(allow_loopback_http && parsed.scheme() == "http" && loopback)
    {
        return Err(OAuthError::InsecureUrl(field));
    }
    Ok(parsed)
}

/// Requests that carry credentials or decide where they land (token, metadata) must not follow
/// redirects: a 307/308 would resend the form to another host, or downgrade to plain HTTP.
pub fn redirect_free_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        maho_support::http::client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("a reqwest client with only a redirect policy builds")
    })
}
