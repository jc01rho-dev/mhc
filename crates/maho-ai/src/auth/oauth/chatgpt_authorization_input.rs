//! Manual authorization input for ChatGPT subscription OAuth.

use url::Url;

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct AuthorizationInput {
    pub code: Option<String>,
    pub state: Option<String>,
    /// The RFC 6749 section 4.1.2.1 error of a redirect that carries no code.
    pub error: Option<String>,
}

fn from_query(pairs: url::form_urlencoded::Parse<'_>) -> AuthorizationInput {
    let mut input = AuthorizationInput::default();
    for (key, val) in pairs {
        match key.as_ref() {
            "code" => input.code = Some(val.into_owned()),
            "state" => input.state = Some(val.into_owned()),
            "error" => input.error = Some(val.into_owned()),
            _ => {}
        }
    }
    input
}

pub(super) fn parse_authorization_input(input: &str) -> AuthorizationInput {
    let value = input.trim();
    if value.is_empty() {
        return AuthorizationInput::default();
    }

    if let Ok(url) = Url::parse(value) {
        return from_query(url.query_pairs());
    }

    if value.contains('#') {
        let mut parts = value.split('#');
        let code = parts.next().map(str::to_string);
        let state = parts.next().map(str::to_string);
        return AuthorizationInput {
            code,
            state,
            error: None,
        };
    }

    if value.contains("code=") || value.contains("state=") || value.starts_with('?') {
        let query = value.strip_prefix('?').unwrap_or(value);
        return from_query(url::form_urlencoded::parse(query.as_bytes()));
    }

    AuthorizationInput {
        code: Some(value.to_string()),
        state: None,
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expected(code: Option<&str>, state: Option<&str>) -> AuthorizationInput {
        AuthorizationInput {
            code: code.map(str::to_string),
            state: state.map(str::to_string),
            error: None,
        }
    }

    #[test]
    fn blank_input_parses_to_nothing() {
        assert_eq!(parse_authorization_input(""), AuthorizationInput::default());
        assert_eq!(
            parse_authorization_input("   "),
            AuthorizationInput::default()
        );
    }

    #[test]
    fn absolute_redirect_url_parses_code_and_state() {
        let parsed =
            parse_authorization_input("http://localhost:53692/callback?code=abc&state=xyz");
        assert_eq!(parsed, expected(Some("abc"), Some("xyz")));
    }

    #[test]
    fn declined_redirect_parses_its_error_and_state() {
        for input in [
            "http://localhost:53692/callback?error=access_denied&state=xyz",
            "?error=access_denied&state=xyz",
        ] {
            assert_eq!(
                parse_authorization_input(input),
                AuthorizationInput {
                    error: Some("access_denied".to_string()),
                    ..expected(None, Some("xyz"))
                },
                "{input}"
            );
        }
    }

    #[test]
    fn hash_pair_parses_code_and_state() {
        assert_eq!(
            parse_authorization_input("abc#xyz"),
            expected(Some("abc"), Some("xyz"))
        );
    }

    #[test]
    fn query_string_without_url_parses_both_params() {
        assert_eq!(
            parse_authorization_input("code=abc&state=xyz"),
            expected(Some("abc"), Some("xyz"))
        );
        assert_eq!(
            parse_authorization_input("state=xyz&code=abc"),
            expected(Some("abc"), Some("xyz"))
        );
    }

    #[test]
    fn query_string_without_a_code_parses_its_state() {
        assert_eq!(
            parse_authorization_input("?state=own-state"),
            expected(None, Some("own-state"))
        );
        assert_eq!(
            parse_authorization_input("state=own-state"),
            expected(None, Some("own-state"))
        );
    }

    #[test]
    fn bare_code_is_returned_as_the_code() {
        assert_eq!(
            parse_authorization_input("plain-code"),
            expected(Some("plain-code"), None)
        );
        assert_eq!(
            parse_authorization_input("  plain-code  "),
            expected(Some("plain-code"), None)
        );
    }

    #[test]
    fn url_without_params_yields_no_code_or_state() {
        assert_eq!(
            parse_authorization_input("https://example.com/callback"),
            AuthorizationInput::default()
        );
    }
}
