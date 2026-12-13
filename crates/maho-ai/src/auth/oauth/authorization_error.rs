//! Port of senpi packages/ai/src/utils/oauth-authorization-error.ts.

use std::collections::BTreeMap;

const MAX_TEXT_CHARS: usize = 300;

/// Printable ASCII, one line, bounded: the redirect's query values come from whoever requested the
/// loopback URL.
fn bounded_text(value: &str) -> String {
    let mut cleaned = String::with_capacity(value.len());
    let mut in_gap = false;
    for ch in value.chars() {
        if ('\u{20}'..='\u{7e}').contains(&ch) {
            cleaned.push(ch);
            in_gap = false;
        } else if !in_gap {
            cleaned.push(' ');
            in_gap = true;
        }
    }
    cleaned.trim().chars().take(MAX_TEXT_CHARS).collect()
}

/// The authorization server redirected back with an RFC 6749 section 4.1.2.1 error instead of a
/// code, for example `access_denied` with `account_on_hold`. Raised only for a redirect whose
/// `state` matched the pending login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthAuthorizationError {
    provider_name: String,
    pub error: String,
    pub error_description: Option<String>,
    pub error_uri: Option<String>,
}

impl std::fmt::Display for OAuthAuthorizationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} authorization failed ({}",
            self.provider_name, self.error
        )?;
        if let Some(description) = &self.error_description {
            write!(f, ": {description}")?;
        }
        f.write_str(")")
    }
}

impl std::error::Error for OAuthAuthorizationError {}

impl OAuthAuthorizationError {
    /// `new OAuthAuthorizationError(providerName, params)`.
    pub fn new(provider_name: &str, params: &BTreeMap<String, String>) -> Self {
        let text = |key: &str| {
            params
                .get(key)
                .map(|value| bounded_text(value))
                .filter(|value| !value.is_empty())
        };
        Self {
            provider_name: provider_name.to_owned(),
            error: text("error").unwrap_or_else(|| "unknown_error".into()),
            error_description: text("error_description"),
            error_uri: text("error_uri"),
        }
    }

    pub fn provider_name(&self) -> &str {
        &self.provider_name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn keeps_the_provider_error_and_its_description() {
        let error = OAuthAuthorizationError::new(
            "Devin",
            &params(&[
                ("error", "access_denied"),
                ("error_description", "account_on_hold"),
                ("error_uri", "https://example.com/restricted"),
            ]),
        );
        assert_eq!(error.error, "access_denied");
        assert_eq!(error.error_description.as_deref(), Some("account_on_hold"));
        assert_eq!(
            error.error_uri.as_deref(),
            Some("https://example.com/restricted")
        );
        assert_eq!(
            error.to_string(),
            "Devin authorization failed (access_denied: account_on_hold)"
        );
    }

    #[test]
    fn bounds_the_redirect_values_to_one_printable_line() {
        let long = "x".repeat(400);
        let error = OAuthAuthorizationError::new(
            "ChatGPT",
            &params(&[
                ("error", "server_error\nsecond line"),
                ("error_description", &format!("hold\u{0}on {long}")),
            ]),
        );
        assert_eq!(error.error, "server_error second line");
        let description = error.error_description.expect("description");
        assert_eq!(description.chars().count(), MAX_TEXT_CHARS);
        assert!(description.starts_with("hold on xxx"));
        assert!(
            description
                .chars()
                .all(|ch| ('\u{20}'..='\u{7e}').contains(&ch))
        );
    }

    #[test]
    fn an_empty_redirect_error_is_unknown() {
        let error = OAuthAuthorizationError::new("OpenAI", &params(&[("error", "")]));
        assert_eq!(error.error, "unknown_error");
        assert_eq!(error.error_description, None);
        assert_eq!(
            error.to_string(),
            "OpenAI authorization failed (unknown_error)"
        );
    }
}
