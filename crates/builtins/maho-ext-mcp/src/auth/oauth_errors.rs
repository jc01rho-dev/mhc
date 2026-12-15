use super::token_store::TokenStoreError;
use crate::errors::{McpError, McpErrorKind, has_status_word};
use serde_json::Value;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthFailureKind {
    AuthorizationDenied,
    S256Unsupported,
    NeedsAuth,
    InvalidGrant,
    Transient,
    StateMismatch,
    ExpiredCode,
    NoVerifier,
    Headless,
    MissingEnv,
    ResourceMismatch,
}
#[derive(Debug, Clone, thiserror::Error)]
#[error("{error}")]
pub struct OAuthFlowError {
    pub oauth_kind: OAuthFailureKind,
    pub terminal: bool,
    pub error: McpError,
    /// RFC 6749 section 5.2 / 4.1.2.1 `error` the authorization server answered with (senpi#7859).
    pub oauth_error: Option<String>,
    /// Its `error_description`, printable and bounded.
    pub oauth_error_description: Option<String>,
}
impl OAuthFlowError {
    pub fn new(kind: OAuthFailureKind, message: impl Into<String>) -> Self {
        Self {
            oauth_kind: kind,
            terminal: kind != OAuthFailureKind::Transient,
            error: McpError::new(McpErrorKind::Auth, message),
            oauth_error: None,
            oauth_error_description: None,
        }
    }
    /// Names the authorization server's own answer (senpi#7859), which decides what a refusal drops. Only an
    /// identifier the server could have sent is kept, bounded like the description.
    pub fn with_oauth_code(mut self, code: impl Into<String>, description: Option<&str>) -> Self {
        let code = bounded_oauth_text(&code.into());
        self.oauth_error = (!code.is_empty()).then_some(code);
        self.oauth_error_description = description
            .map(bounded_oauth_text)
            .filter(|text| !text.is_empty());
        self
    }
    /// A server-named `needs_auth` failure (upstream `clientError`).
    pub fn needs_auth(message: impl Into<String>, server_name: Option<String>) -> Self {
        let mut failure = Self::new(OAuthFailureKind::NeedsAuth, message);
        failure.error.server_name = server_name;
        failure
    }
    pub fn from_token_store(error: TokenStoreError) -> Self {
        Self::new(
            OAuthFailureKind::Transient,
            format!("OAuth token store unavailable: {error}"),
        )
    }
}
/// Text an authorization server sent, as it may be shown: printable ASCII on one line, at most 300 characters.
pub fn bounded_oauth_text(text: &str) -> String {
    text.chars()
        .map(|c| if (' '..='~').contains(&c) { c } else { ' ' })
        .collect::<String>()
        .trim()
        .chars()
        .take(300)
        .collect()
}

/// The authorization server's RFC 6749 section 5.2 `error` and `error_description` (senpi#7859).
pub fn describe_oauth_error(error: &OAuthFlowError) -> String {
    let Some(code) = error.oauth_error.as_deref() else {
        return bounded_oauth_text(&error.error.message);
    };
    match error.oauth_error_description.as_deref() {
        Some(description) if !description.is_empty() => format!("{code}: {description}"),
        _ => code.to_owned(),
    }
}

/// The authorization server refused the client itself (RFC 6749 section 5.2 `invalid_client` or
/// `unauthorized_client`), not the code: such a client cannot sign in again.
pub fn oauth_error_is_rejected_client(error: &OAuthFlowError) -> bool {
    matches!(
        error.oauth_error.as_deref(),
        Some("invalid_client" | "unauthorized_client")
    )
}

pub fn is_invalid_grant(error: &Value) -> bool {
    if let Some(code) = error.get("errorCode").and_then(Value::as_str) {
        return [
            "invalid_grant",
            "invalid_token",
            "invalid_client",
            "unauthorized_client",
        ]
        .contains(&code);
    }
    let text = error_text(error).to_lowercase();
    text.contains("invalid_grant") || text.contains("invalid_token")
}
/// What a refused refresh means for the stored sign-in, by the RFC 6749 section 5.2 `error` code (senpi#7859):
/// `grant_rejected` spends the grant (drop its tokens, keep the registration), `client_rejected` refuses the client
/// (drop tokens and registration), `refused` needs a new sign-in but drops nothing, and `transient` is retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenEndpointFailure {
    GrantRejected,
    ClientRejected,
    Refused,
    Transient,
}

/// How a token-endpoint failure reads as an `OAuthFailureKind` (senpi#7859), the same split `refused_error` reports: a
/// spent grant is `invalid_grant` and every other refusal asks for a new sign-in. What a refusal *drops* is decided
/// by `refused_record`, and a code exchange reads the server's own code rather than this family (`oauth.rs`).
impl From<TokenEndpointFailure> for OAuthFailureKind {
    fn from(failure: TokenEndpointFailure) -> Self {
        match failure {
            TokenEndpointFailure::GrantRejected => OAuthFailureKind::InvalidGrant,
            TokenEndpointFailure::ClientRejected | TokenEndpointFailure::Refused => {
                OAuthFailureKind::NeedsAuth
            }
            TokenEndpointFailure::Transient => OAuthFailureKind::Transient,
        }
    }
}

const TRANSIENT_OAUTH_CODES: [&str; 3] = ["temporarily_unavailable", "server_error", "slow_down"];

pub fn classify_token_endpoint_failure(error: &Value) -> TokenEndpointFailure {
    let Some(code) = oauth_error_code(error) else {
        return TokenEndpointFailure::Transient;
    };
    if TRANSIENT_OAUTH_CODES.contains(&code) {
        return TokenEndpointFailure::Transient;
    }
    if code == "invalid_grant" || code == "invalid_token" {
        return TokenEndpointFailure::GrantRejected;
    }
    if code == "invalid_client" || code == "unauthorized_client" {
        return TokenEndpointFailure::ClientRejected;
    }
    TokenEndpointFailure::Refused
}

/// The four terminal RFC 6749 section 5.2 codes a code exchange retires (upstream `isInvalidGrant`, senpi#7859): the
/// authorization code it carried is spent, whether the grant or the client was refused.
pub fn refused_authorization_code(error: &OAuthFlowError) -> bool {
    matches!(
        error.oauth_error.as_deref(),
        Some("invalid_grant" | "invalid_token" | "invalid_client" | "unauthorized_client")
    )
}

/// The machine-readable RFC 6749 section 5.2 `error` of a failed token request: an SDK-shaped value carries
/// `errorCode`, a raw token-endpoint body carries `error` (senpi#7859). Only a bounded identifier is accepted.
pub fn oauth_error_code(error: &Value) -> Option<&str> {
    error
        .get("errorCode")
        .and_then(Value::as_str)
        .or_else(|| error.get("error").and_then(Value::as_str))
        .filter(|code| {
            !code.is_empty() && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

pub fn is_transient_token_error(error: &Value) -> bool {
    if is_invalid_grant(error) {
        return false;
    }
    if error
        .get("errorCode")
        .and_then(Value::as_str)
        .is_some_and(|code| {
            ["temporarily_unavailable", "server_error", "slow_down"].contains(&code)
        })
    {
        return true;
    }
    let text = error_text(error).to_lowercase();
    has_status_word(&text, &["500", "502", "503", "504"])
        || text.contains("econnrefused")
        || text.contains("network")
}
fn error_text(error: &Value) -> String {
    match error {
        Value::String(s) => s.clone(),
        Value::Object(_) => format!(
            "{} {}",
            error.get("name").and_then(Value::as_str).unwrap_or("Error"),
            error.get("message").and_then(Value::as_str).unwrap_or("")
        ),
        _ => error.to_string(),
    }
}
