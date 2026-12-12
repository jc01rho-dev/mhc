//! Port of senpi mcp/modern/errors.ts: local MRTR failures with fixed, payload-free messages.
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpMrtrErrorCode {
    RoundLimit,
    InputLimit,
    InvalidInput,
    UnsupportedInput,
    ProcessingUnavailable,
    InvalidResult,
    ContextChanged,
    Cancelled,
    Timeout,
    TransportFailed,
    ServerError,
    ToolUnavailable,
    TaskTimeout,
    TaskFailed,
    TaskCancelled,
}
impl McpMrtrErrorCode {
    pub const ALL: [Self; 15] = [
        Self::RoundLimit,
        Self::InputLimit,
        Self::InvalidInput,
        Self::UnsupportedInput,
        Self::ProcessingUnavailable,
        Self::InvalidResult,
        Self::ContextChanged,
        Self::Cancelled,
        Self::Timeout,
        Self::TransportFailed,
        Self::ServerError,
        Self::ToolUnavailable,
        Self::TaskTimeout,
        Self::TaskFailed,
        Self::TaskCancelled,
    ];
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RoundLimit => "MCP_MRTR_ROUND_LIMIT",
            Self::InputLimit => "MCP_MRTR_INPUT_LIMIT",
            Self::InvalidInput => "MCP_MRTR_INVALID_INPUT",
            Self::UnsupportedInput => "MCP_MRTR_UNSUPPORTED_INPUT",
            Self::ProcessingUnavailable => "MCP_MRTR_PROCESSING_UNAVAILABLE",
            Self::InvalidResult => "MCP_MRTR_INVALID_RESULT",
            Self::ContextChanged => "MCP_MRTR_CONTEXT_CHANGED",
            Self::Cancelled => "MCP_MRTR_CANCELLED",
            Self::Timeout => "MCP_MRTR_TIMEOUT",
            Self::TransportFailed => "MCP_MRTR_TRANSPORT_FAILED",
            Self::ServerError => "MCP_MRTR_SERVER_ERROR",
            Self::ToolUnavailable => "MCP_MRTR_TOOL_UNAVAILABLE",
            Self::TaskTimeout => "MCP_TASK_TIMEOUT",
            Self::TaskFailed => "MCP_TASK_FAILED",
            Self::TaskCancelled => "MCP_TASK_CANCELLED",
        }
    }
    pub const fn message(self) -> &'static str {
        match self {
            Self::RoundLimit => {
                "Request stopped after 8 input rounds; start a new request to continue."
            }
            Self::InputLimit => "Server input exceeds the client's supported limits.",
            Self::InvalidInput => "Server returned an invalid input request or form schema.",
            Self::UnsupportedInput => "Server requested an undeclared client feature.",
            Self::ProcessingUnavailable => "Elicitation processing unavailable.",
            Self::InvalidResult => "Server returned an unsupported or invalid result type/shape.",
            Self::ContextChanged => {
                "Request stopped because its session or server authorization changed."
            }
            Self::Cancelled => "Request was canceled before completion.",
            Self::Timeout => "Request exceeded its operation deadline.",
            Self::TransportFailed => {
                "Request could not complete; it was not automatically replayed."
            }
            Self::ServerError => "MCP server returned an error.",
            Self::ToolUnavailable => {
                "The server no longer offers this tool; it is no longer available and its catalog is being refreshed."
            }
            Self::TaskTimeout => {
                "Task exceeded SENPI_MCP_TASK_TIMEOUT_MS; cancellation was requested."
            }
            Self::TaskFailed => "Task failed with a JSON-RPC error.",
            Self::TaskCancelled => "Task was cancelled by the server.",
        }
    }
    pub fn parse(code: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|candidate| candidate.as_str() == code)
    }
}

/// Upstream `McpMrtrError`: `source = "local"`, never retriable.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct McpMrtrError {
    pub code: McpMrtrErrorCode,
    pub remote_code: Option<i64>,
    /// The server's own error text, already bounded and redacted; set only for an operation that never sent a
    /// private answer (upstream `remoteMessage`).
    pub remote_message: Option<String>,
    /// The HTTP status of a failure that carried no JSON-RPC body (upstream `httpStatus`).
    pub http_status: Option<u16>,
    pub message: String,
}
/// Server-facing details of an MRTR failure (upstream `McpMrtrErrorDetails`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpMrtrErrorDetails {
    pub remote_message: Option<String>,
    pub http_status: Option<u16>,
}
impl McpMrtrError {
    pub const SOURCE: &'static str = "local";
    pub const RETRIABLE: bool = false;
    pub fn new(code: McpMrtrErrorCode) -> Self {
        Self::with(code, None, None)
    }
    pub fn with(code: McpMrtrErrorCode, remote_code: Option<i64>, task_id: Option<&str>) -> Self {
        Self::with_details(code, remote_code, task_id, McpMrtrErrorDetails::default())
    }
    pub fn with_details(
        code: McpMrtrErrorCode,
        remote_code: Option<i64>,
        task_id: Option<&str>,
        details: McpMrtrErrorDetails,
    ) -> Self {
        let prefix = task_id.map_or_else(String::new, |id| format!("Task {id}: "));
        let remote = remote_code.map_or_else(String::new, |code| format!(" (remote code {code})"));
        let status = details
            .http_status
            .map_or_else(String::new, |status| format!(" (HTTP {status})"));
        let text = details
            .remote_message
            .as_deref()
            .map_or_else(String::new, |text| format!(": {text}"));
        Self {
            code,
            remote_code,
            remote_message: details.remote_message,
            http_status: details.http_status,
            message: format!("{prefix}{}{remote}{status}{text}", code.message()),
        }
    }
}
impl From<McpMrtrError> for crate::errors::McpError {
    fn from(error: McpMrtrError) -> Self {
        let mut mapped = Self::new(crate::errors::McpErrorKind::Protocol, error.message.clone());
        mapped.phase = Some("mrtr".into());
        mapped.retriable = McpMrtrError::RETRIABLE;
        mapped.cause = Some(Box::new(json!({
            "name": "McpMrtrError",
            "source": McpMrtrError::SOURCE,
            "code": error.code.as_str(),
            "remoteCode": error.remote_code,
            "remoteMessage": error.remote_message,
            "httpStatus": error.http_status,
        })));
        mapped
    }
}
/// Recover an MRTR failure that crossed an `McpError` boundary (upstream `instanceof McpMrtrError`).
pub fn as_mcp_mrtr_error(error: &crate::errors::McpError) -> Option<McpMrtrError> {
    let cause = error.cause.as_deref()?;
    if cause.get("name").and_then(Value::as_str) != Some("McpMrtrError") {
        return None;
    }
    let code = McpMrtrErrorCode::parse(cause.get("code").and_then(Value::as_str)?)?;
    Some(McpMrtrError {
        code,
        remote_code: cause.get("remoteCode").and_then(Value::as_i64),
        remote_message: cause
            .get("remoteMessage")
            .and_then(Value::as_str)
            .map(str::to_owned),
        http_status: cause
            .get("httpStatus")
            .and_then(Value::as_u64)
            .and_then(|status| u16::try_from(status).ok()),
        message: error.message.clone(),
    })
}
