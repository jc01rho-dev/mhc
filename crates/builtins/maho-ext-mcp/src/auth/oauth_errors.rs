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
    /// Names the authorization server's own answer (senpi#7859), bounded for display.
    pub fn with_oauth_code(mut self, code: impl Into<String>, description: Option<&str>) -> Self {
        self.oauth_error = Some(code.into());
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

/// The server named this refusal `invalid_grant` (RFC 6749 section 5.2): the authorization code is spent.
pub fn oauth_error_code_is_invalid_grant(error: &OAuthFlowError) -> bool {
    error.oauth_error.as_deref() == Some("invalid_grant")
}

/// The authorization server refused the client itself (`invalid_client`/`unauthorized_client`), not the code.
pub fn oauth_error_is_rejected_client(error: &OAuthFlowError) -> bool {
    matches!(
        error.oauth_error.as_deref(),
        Some("invalid_client" | "unauthorized_client")
    )
}

pub fn oauth_error_kind_for_code(code: &str) -> OAuthFailureKind {
    if [
        "invalid_grant",
        "invalid_token",
        "invalid_client",
        "unauthorized_client",
    ]
    .contains(&code)
    {
        OAuthFailureKind::InvalidGrant
    } else {
        OAuthFailureKind::Transient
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
