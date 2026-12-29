use crate::{
    connection::{ServerConnection, ServerConnectionState},
    errors::{McpError, McpErrorKind, is_mcp_session_expired_error, is_retriable_mcp_error},
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
pub const MCP_PING_STALE_MS: u64 = 30000;
pub const MCP_PING_TIMEOUT_MS: u64 = 2000;
/// Upstream `headlessAuthError`.
fn headless_auth_error(connection: &ServerConnection, cause: Option<&McpError>) -> McpError {
    let mut error = McpError::new(
        McpErrorKind::Auth,
        format!(
            "MCP server {} needs OAuth. Run {} in a terminal, then /mcp auth-start {} and /mcp auth-complete {} <redirect-url>.",
            connection.server_name,
            maho_core::config::app_command(),
            connection.server_name,
            connection.server_name
        ),
    );
    error.phase = Some("auth".into());
    error.server_name = Some(connection.server_name.clone());
    error.cause = cause.map(|cause| Box::new(error_value(cause)));
    error
}
/// A needs-auth failure from connect or renew surfaces as the headless sign-in instruction.
fn headless_on_needs_auth(connection: &ServerConnection, error: McpError) -> McpError {
    if crate::needs_auth::is_mcp_needs_auth_error(&error) {
        headless_auth_error(connection, Some(&error))
    } else {
        error
    }
}
pub fn mark_mcp_connection_needs_auth(
    connection: &ServerConnection,
    cause: &McpError,
) -> Option<McpError> {
    if !crate::needs_auth::is_mcp_needs_auth_error(cause) {
        return None;
    }
    let error = headless_auth_error(connection, Some(cause));
    connection.mark_failure(ServerConnectionState::NeedsAuth, Some(error.clone()));
    Some(error)
}
fn error_value(error: &McpError) -> Value {
    json!({"message":error.message,"retriable":error.retriable,"cause":error.cause})
}
fn expired(connection: &ServerConnection, cause: McpError, retriable: bool) -> McpError {
    let suffix = if retriable {
        "reinitializing once".into()
    } else {
        format!(
            "reinitialize retry also expired; run /mcp reconnect {}",
            connection.server_name
        )
    };
    let mut error = McpError::new(
        McpErrorKind::SessionExpired,
        format!(
            "MCP server {} session expired; {suffix}",
            connection.server_name
        ),
    );
    error.phase = Some("session".into());
    error.server_name = Some(connection.server_name.clone());
    error.retriable = retriable;
    error.cause = Some(Box::new(error_value(&cause)));
    error
}
fn failed_send(connection: &ServerConnection, cause: &McpError, retriable: bool) -> McpError {
    let suffix = if retriable {
        "reconnecting once before retry".into()
    } else {
        format!(
            "post-reconnect retry also failed; run /mcp reconnect {}",
            connection.server_name
        )
    };
    let mut error = McpError::new(
        McpErrorKind::Connect,
        format!(
            "MCP server {} failed to send tool call; {suffix}",
            connection.server_name
        ),
    );
    error.phase = Some("call".into());
    error.server_name = Some(connection.server_name.clone());
    error.retriable = retriable;
    error.cause = Some(Box::new(error_value(cause)));
    error
}
pub async fn with_mcp_session_expiry_retry<T, F, Fut>(
    connection: &Arc<ServerConnection>,
    mut operation: F,
) -> Result<T, McpError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, McpError>>,
{
    match operation().await {
        Ok(value) => Ok(value),
        // A local MRTR failure is final: never reconnect and replay it.
        Err(error) if crate::modern::errors::as_mcp_mrtr_error(&error).is_some() => Err(error),
        Err(error) if is_mcp_session_expired_error(&error_value(&error)) => {
            connection.mark_failure(
                ServerConnectionState::Degraded,
                Some(expired(connection, error, true)),
            );
            connection.renew().await?;
            match operation().await {
                Err(error) if is_mcp_session_expired_error(&error_value(&error)) => {
                    let error = expired(connection, error, false);
                    connection.mark_failure(ServerConnectionState::Suspended, Some(error.clone()));
                    Err(error)
                }
                result => result,
            }
        }
        Err(error) => Err(error),
    }
}
pub async fn with_mcp_retriable_failed_send_retry<T, F, Fut>(
    connection: &Arc<ServerConnection>,
    operation: F,
) -> Result<T, McpError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, McpError>>,
{
    retry_failed_send(connection, operation, is_retriable_mcp_error).await
}
/// The `tools/call` variant of [`with_mcp_retriable_failed_send_retry`]: only a failure of the connection itself
/// replays the call. A gateway status (502, 503) is left to the HTTP retry layer, which resends a `tools/call` only
/// where it cannot have run.
pub async fn with_mcp_connection_failed_send_retry<T, F, Fut>(
    connection: &Arc<ServerConnection>,
    operation: F,
) -> Result<T, McpError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, McpError>>,
{
    retry_failed_send(
        connection,
        operation,
        crate::errors::is_connection_failure_mcp_error,
    )
    .await
}
async fn retry_failed_send<T, F, Fut>(
    connection: &Arc<ServerConnection>,
    mut operation: F,
    retriable: impl Fn(&Value) -> bool,
) -> Result<T, McpError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, McpError>>,
{
    match operation().await {
        Ok(value) => Ok(value),
        Err(error) if crate::modern::errors::as_mcp_mrtr_error(&error).is_some() => Err(error),
        Err(error)
            if retriable(&error_value(&error))
                && !is_mcp_session_expired_error(&error_value(&error)) =>
        {
            connection.mark_failure(
                ServerConnectionState::Degraded,
                Some(failed_send(connection, &error, true)),
            );
            connection.renew().await?;
            let result = operation().await;
            if let Err(error) = &result
                && retriable(&error_value(error))
                && !is_mcp_session_expired_error(&error_value(error))
            {
                connection.mark_failure(
                    ServerConnectionState::Degraded,
                    Some(failed_send(connection, error, false)),
                );
            }
            result
        }
        Err(error) => Err(error),
    }
}
/// Upstream `ensureMcpToolCallConnection` for origin-bound prompt/resource requests: fresh auth first, then a
/// lazy connect, so the request's origin is taken against the client it will actually use.
pub async fn ensure_mcp_tool_call_connection(
    connection: &Arc<ServerConnection>,
    ensure_fresh: Option<&crate::catalog::McpCatalogCallback>,
) -> Result<(), McpError> {
    if let Some(ensure_fresh) = ensure_fresh
        && let Err(error) = ensure_fresh().await
    {
        return Err(mark_mcp_connection_needs_auth(connection, &error).unwrap_or(error));
    }
    if matches!(
        connection.state(),
        ServerConnectionState::Idle | ServerConnectionState::Connecting
    ) {
        connection
            .connect()
            .await
            .map_err(|error| headless_on_needs_auth(connection, error))?;
    }
    Ok(())
}
/// Upstream `probeMcpLiveness`: the one liveness probe for both eras. Legacy sends `ping`; 2026-07-28 removed
/// `ping`, so a modern connection asks `server/discover`, and any JSON-RPC answer (even an error) proves the server
/// is alive. Only a transport failure or a timeout fails.
pub async fn probe_mcp_liveness(
    connection: &ServerConnection,
    timeout: Duration,
) -> Result<(), McpError> {
    let client = connection.client()?;
    if !crate::modern::request::is_modern_mcp_client(&client) {
        return client.request("ping", json!({}), timeout).await.map(drop);
    }
    match client.request("server/discover", json!({}), timeout).await {
        Ok(_) => Ok(()),
        Err(error)
            if crate::modern::errors::as_mcp_mrtr_error(&error).is_some_and(|error| {
                error.code == crate::modern::errors::McpMrtrErrorCode::ServerError
            }) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}
#[derive(Default)]
pub struct McpHealthState {
    validation: tokio::sync::Mutex<Option<tokio::time::Instant>>,
    /// Upstream `requestsInFlight`: requests on the wire through `track_mcp_request`.
    requests_in_flight: AtomicUsize,
}
impl McpHealthState {
    /// Upstream `trackMcpRequest`: while the request is on the wire no probe is sent, and its answer counts as one.
    pub async fn track_mcp_request<T, Fut>(&self, request: Fut) -> Result<T, McpError>
    where
        Fut: std::future::Future<Output = Result<T, McpError>>,
    {
        struct InFlight<'a>(&'a AtomicUsize);
        impl Drop for InFlight<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        self.requests_in_flight.fetch_add(1, Ordering::AcqRel);
        let _in_flight = InFlight(&self.requests_in_flight);
        let result = request.await;
        if result.is_ok() {
            *self.validation.lock().await = Some(tokio::time::Instant::now());
        }
        result
    }
    fn busy(&self) -> bool {
        self.requests_in_flight.load(Ordering::Acquire) > 0
    }
    pub async fn ensure_connection(
        &self,
        connection: &Arc<ServerConnection>,
    ) -> Result<(), McpError> {
        let mut successful = self.validation.lock().await;
        match connection.state() {
            ServerConnectionState::Idle | ServerConnectionState::Connecting => {
                connection
                    .connect()
                    .await
                    .map_err(|error| headless_on_needs_auth(connection, error))?;
            }
            ServerConnectionState::NeedsAuth => return Err(headless_auth_error(connection, None)),
            ServerConnectionState::Connected => (),
            ServerConnectionState::Disabled
            | ServerConnectionState::Degraded
            | ServerConnectionState::Suspended
            | ServerConnectionState::NeedsClientRegistration => {
                connection
                    .renew()
                    .await
                    .map_err(|error| headless_on_needs_auth(connection, error))?;
                *successful = Some(tokio::time::Instant::now());
                return Ok(());
            }
        }
        // A modern connection has no session to validate; a failed request reports a dead server by itself.
        let client = connection.client()?;
        if crate::modern::request::is_modern_mcp_client(&client) {
            return Ok(());
        }
        // A request on the wire is itself the liveness evidence; a single-threaded server could not answer a probe now.
        if self.busy() {
            return Ok(());
        }
        if successful.is_some_and(|at| at.elapsed() <= Duration::from_millis(MCP_PING_STALE_MS)) {
            return Ok(());
        }
        if let Err(error) =
            probe_mcp_liveness(connection, Duration::from_millis(MCP_PING_TIMEOUT_MS)).await
        {
            // An unanswered probe proves nothing while the transport is open: the server may be slow or busy.
            // Renewing then would abort every request on the connection, so the call goes ahead instead.
            if (error.kind == McpErrorKind::Timeout
                && connection.state() == ServerConnectionState::Connected)
                || self.busy()
            {
                return Ok(());
            }
            connection.mark_failure(ServerConnectionState::Degraded, Some(error));
            connection
                .renew()
                .await
                .map_err(|error| headless_on_needs_auth(connection, error))?;
        }
        *successful = Some(tokio::time::Instant::now());
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn needs_auth_state_fails_with_the_headless_sign_in_error() {
        let root = tempfile::tempdir().unwrap();
        let logger = Arc::new(std::sync::Mutex::new(
            crate::log::McpLogger::new("remote", root.path(), None).unwrap(),
        ));
        let connection = ServerConnection::new(
            "remote",
            crate::config_schema::McpServerConfig {
                enabled: Some(true),
                ..Default::default()
            },
            None,
            logger,
        );
        connection.mark_failure(ServerConnectionState::NeedsAuth, None);
        let error = McpHealthState::default()
            .ensure_connection(&connection)
            .await
            .unwrap_err();
        assert_eq!(error.kind, McpErrorKind::Auth);
        assert_eq!(error.phase.as_deref(), Some("auth"));
        assert_eq!(error.server_name.as_deref(), Some("remote"));
        assert_eq!(
            error.message,
            "MCP server remote needs OAuth. Run mhc in a terminal, then /mcp auth-start remote and /mcp auth-complete remote <redirect-url>."
        );
    }
}
