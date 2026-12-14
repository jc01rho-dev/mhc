use super::token_store::TokenStoreError;
use crate::errors::{McpError, McpErrorKind, has_status_word};
use serde_json::Value;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthFailureKind {
    S256Unsupported,
    NeedsAuth,
    InvalidGrant,
    Transient,
    StateMismatch,
    ExpiredCode,
    NoVerifier,
    Headless,
    MissingEnv,
}
#[derive(Debug, Clone, thiserror::Error)]
#[error("{error}")]
pub struct OAuthFlowError {
    pub oauth_kind: OAuthFailureKind,
    pub terminal: bool,
    pub error: McpError,
}
impl OAuthFlowError {
    pub fn new(kind: OAuthFailureKind, message: impl Into<String>) -> Self {
        Self {
            oauth_kind: kind,
            terminal: kind != OAuthFailureKind::Transient,
            error: McpError::new(McpErrorKind::Auth, message),
        }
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

impl From<TokenEndpointFailure> for OAuthFailureKind {
    fn from(failure: TokenEndpointFailure) -> Self {
        match failure {
            // A spent grant or a refused client is terminal: the stored sign-in cannot be used again as it is.
            TokenEndpointFailure::GrantRejected | TokenEndpointFailure::ClientRejected => {
                OAuthFailureKind::InvalidGrant
            }
            TokenEndpointFailure::Refused => OAuthFailureKind::NeedsAuth,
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

/// The machine-readable RFC 6749 section 5.2 `error` of a failed token request.
/// The RFC 6749 section 5.2 `error` of a failure: the token endpoint answers `{"error": …}` over the wire, while an
/// already-classified `OAuthFlowError` carries its own `errorCode` (senpi#7859).
pub fn oauth_error_code(error: &Value) -> Option<&str> {
    error
        .get("errorCode")
        .and_then(Value::as_str)
        .or_else(|| error.get("error").and_then(Value::as_str))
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
