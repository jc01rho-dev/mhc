//! Port of senpi mcp/expose/call.ts (v2026.10.27-2): one MCP tool call through the connection's lifecycle,
//! session-expiry and failed-send retries, with progress forwarded and failures redacted.
//!
//! An entry offered by a session registration carries its invocation resolver: each attempt resolves the call
//! against the live catalog and the permission dispatch fence (invocation.ts) and sends to the entry it resolved,
//! re-resolving whenever the fence no longer holds. Entries built without a resolver call the offered entry.
use crate::{
    catalog::McpToolCatalogEntry,
    errors::McpError,
    invocation::{McpInvocation, McpInvocationError, McpPreparedInvocation, McpReadyInvocation},
};
use maho_ext_api::{ToolContent, ToolError, ToolResult};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_PROGRESS_TOKEN: AtomicU64 = AtomicU64::new(0);
/// A tool call that reports progress keeps running up to this many request timeouts (upstream
/// `MCP_TOOL_CALL_TOTAL_TIMEOUT_FACTOR`).
pub const MCP_TOOL_CALL_TOTAL_TIMEOUT_FACTOR: u32 = 10;

/// What one `callMcpTool` produced: the raw result and the entry it was sent to, or the resolver's refusal.
pub enum McpCallOutcome {
    Called {
        entry: Box<McpToolCatalogEntry>,
        result: Value,
    },
    Refused(McpInvocationError),
}

type UpdateFn<'a> = Option<&'a (dyn Fn(ToolResult) -> Result<(), ToolError> + Send + Sync)>;

/// `callMcpTool` without an agent invocation: the raw `tools/call` result of `entry`, or a redacted
/// `ToolExecError`. A resolver refusal fails with its JSON `{error}` text.
pub async fn call_mcp_tool(
    entry: &McpToolCatalogEntry,
    args: Value,
    call_id: &str,
    signal: &maho_ext_api::AbortSignal,
    on_update: UpdateFn<'_>,
) -> Result<Value, ToolError> {
    match call_mcp_tool_for(entry, args, call_id, signal, on_update, None).await? {
        McpCallOutcome::Called { result, .. } => Ok(result),
        McpCallOutcome::Refused(error) => {
            Err(ToolError::Message(json!({ "error": error }).to_string()))
        }
    }
}

/// `callMcpTool`: the raw `tools/call` result of the entry the call resolved to, the resolver's refusal, or a
/// redacted `ToolExecError`. An MRTR failure keeps its fixed, payload-free message.
pub async fn call_mcp_tool_for(
    entry: &McpToolCatalogEntry,
    args: Value,
    call_id: &str,
    signal: &maho_ext_api::AbortSignal,
    on_update: UpdateFn<'_>,
    invocation: Option<&McpInvocation<'_>>,
) -> Result<McpCallOutcome, ToolError> {
    let operation = || async {
        let Some(resolver) = &entry.invocation else {
            let result = call_offered(entry, &args, call_id, signal, on_update).await?;
            return Ok::<_, McpError>(McpCallOutcome::Called {
                entry: Box::new(entry.clone()),
                result,
            });
        };
        // Readiness and its bounded renewal are not failed remote sends; only a send enters the retry.
        let prepare = || async {
            loop {
                match resolver
                    .resolve(entry, &args, invocation, Some(signal))
                    .await?
                {
                    McpPreparedInvocation::Ready(ready) if !ready.is_current() => continue,
                    prepared => return Ok::<_, McpError>(prepared),
                }
            }
        };
        let next: std::sync::Mutex<Option<McpPreparedInvocation>> =
            std::sync::Mutex::new(Some(prepare().await?));
        let attempt = || async {
            loop {
                let taken = next
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                let ready: Box<McpReadyInvocation> = match match taken {
                    Some(prepared) => prepared,
                    None => prepare().await?,
                } {
                    McpPreparedInvocation::Refused(error) => {
                        return Ok::<_, McpError>(McpCallOutcome::Refused(error));
                    }
                    McpPreparedInvocation::Ready(ready) => ready,
                };
                // The fence checked immediately before the send.
                if !ready.is_current() {
                    continue;
                }
                // While the call is on the wire no liveness probe is sent; its answer counts as one. The request goes
                // to `ready.entry`, so its own runtime tracks it.
                let result = match &ready.entry.runtime {
                    Some(runtime) => {
                        runtime
                            .health
                            .track_mcp_request(send(
                                &ready.entry,
                                &args,
                                call_id,
                                signal,
                                on_update,
                            ))
                            .await?
                    }
                    None => send(&ready.entry, &args, call_id, signal, on_update).await?,
                };
                return Ok(McpCallOutcome::Called {
                    entry: Box::new(ready.entry),
                    result,
                });
            }
        };
        match entry.runtime.as_ref() {
            Some(runtime) => {
                crate::health::with_mcp_connection_failed_send_retry(&runtime.connection, attempt)
                    .await
            }
            None => attempt().await,
        }
    };
    let result = if let Some(runtime) = &entry.runtime {
        runtime
            .lifecycle
            .run_call(crate::health::with_mcp_session_expiry_retry(
                &runtime.connection,
                operation,
            ))
            .await
    } else {
        operation().await
    };
    result.map_err(|error| {
        ToolError::Message(
            if crate::modern::errors::as_mcp_mrtr_error(&error).is_some() {
                error.message.clone()
            } else {
                maho_core::config_reference_redaction::redact_resolved_reference_values(
                    &format!("ToolExecError: {error}"),
                    "<redacted>",
                )
            },
        )
    })
}

/// The offered entry's call without a resolver: fresh auth and connection, then the send with its retry.
async fn call_offered(
    entry: &McpToolCatalogEntry,
    args: &Value,
    call_id: &str,
    signal: &maho_ext_api::AbortSignal,
    on_update: UpdateFn<'_>,
) -> Result<Value, McpError> {
    {
        if let Some(ensure_fresh) = &entry.ensure_fresh
            && let Err(error) = ensure_fresh().await
        {
            return Err(entry
                .runtime
                .as_ref()
                .map(|runtime| &runtime.connection)
                .or(entry.connection.as_ref())
                .and_then(|connection| {
                    crate::health::mark_mcp_connection_needs_auth(connection, &error)
                })
                .unwrap_or(error));
        }
        // Resolving the client here surfaces a missing connection before the send's retry.
        let _client = if let Some(runtime) = &entry.runtime {
            runtime
                .health
                .ensure_connection(&runtime.connection)
                .await?;
            if let Some(ensure_connected) = &entry.ensure_connected {
                ensure_connected().await?;
            }
            runtime.connection.client()?
        } else {
            if let Some(ensure_connected) = &entry.ensure_connected {
                ensure_connected().await?;
            }
            match &entry.connection {
                Some(connection) => connection.client()?,
                None => entry.client.clone().ok_or_else(|| {
                    McpError::new(
                        crate::errors::McpErrorKind::Connect,
                        "MCP catalog entry has no connection",
                    )
                })?,
            }
        };
        if let Some(runtime) = &entry.runtime {
            // While the call is on the wire no liveness probe is sent; its answer counts as one.
            crate::health::with_mcp_connection_failed_send_retry(&runtime.connection, || {
                runtime
                    .health
                    .track_mcp_request(send(entry, args, call_id, signal, on_update))
            })
            .await
        } else {
            send(entry, args, call_id, signal, on_update).await
        }
    }
}

/// One `tools/call` to `entry`'s current client, forwarding its progress notifications.
async fn send(
    entry: &McpToolCatalogEntry,
    args: &Value,
    call_id: &str,
    signal: &maho_ext_api::AbortSignal,
    on_update: UpdateFn<'_>,
) -> Result<Value, McpError> {
    let client = if let Some(runtime) = &entry.runtime {
        runtime.connection.client()?
    } else if let Some(connection) = &entry.connection {
        connection.client()?
    } else {
        entry.client.clone().ok_or_else(|| {
            McpError::new(
                crate::errors::McpErrorKind::Connect,
                "MCP catalog entry has no connection",
            )
        })?
    };
    let token = format!(
        "native:{}:{}:{}:{}",
        entry.server,
        entry.tool,
        call_id,
        NEXT_PROGRESS_TOKEN.fetch_add(1, Ordering::Relaxed)
    );
    let mut notifications = client.notifications.subscribe();
    let mut notifications_open = true;
    let call_params = json!({"name":entry.tool,"arguments":args,"_meta":{"progressToken":token}});
    // Progress proves the tool is working: each report restarts the request timeout, and the total cap still ends
    // a call that never answers (upstream `resetTimeoutOnProgress` + `maxTotalTimeout`). The modern engine applies
    // both per attempt; a legacy call is watched here.
    let modern = crate::modern::request::is_modern_mcp_client(&client);
    let idle_timeout = entry.request_timeout;
    let total_timeout = entry.request_timeout * MCP_TOOL_CALL_TOTAL_TIMEOUT_FACTOR;
    let deadline = crate::wrap::McpLinkedSignal::new(vec![signal.clone()]);
    // `mcpRequestOptions(current.requestOrigin?.(), {signal})`: a fresh binding-issued origin per attempt.
    let mut options = crate::request_origin::mcp_request_options(
        entry.request_origin.as_ref().and_then(|origin| origin()),
        Some(deadline.signal.clone()),
    );
    options.max_total_timeout = Some(total_timeout);
    options.reset_timeout_on_progress = true;
    // call.ts `onprogress`: the modern engine reports attempt progress and synthesized task status here.
    let (progress_sender, mut engine_progress) = tokio::sync::mpsc::unbounded_channel::<Value>();
    options.on_progress = Some(std::sync::Arc::new(move |progress: Value| {
        let _ = progress_sender.send(progress);
    }));
    let report = |progress: &Value| -> Result<(), McpError> {
        let Some(update) = on_update else {
            return Ok(());
        };
        let label = format!("{}/{}", entry.server, entry.tool);
        update(ToolResult {
            content: vec![ToolContent::text(
                maho_core::config_reference_redaction::redact_resolved_reference_values(
                    &format_progress(&label, progress),
                    "<redacted>",
                ),
            )],
            details: Some(
                maho_core::config_reference_redaction::redact_resolved_reference_data(
                    &json!({"progress":progress,"server":entry.server,"tool":entry.tool}),
                ),
            ),
            structured_content: None,
            is_error: None,
        })
        .map_err(|error| McpError::new(crate::errors::McpErrorKind::ToolExec, error.to_string()))
    };
    // tool-client.ts: a modern call validates structured output against the declared output schema.
    let request = async {
        if modern {
            crate::tool_client::call_mcp_tool_request(
                &client,
                call_params,
                entry.output_schema.as_ref(),
                entry.request_timeout,
                &options,
            )
            .await
            .map(Value::Object)
        } else {
            client
                .request_with_options("tools/call", call_params, total_timeout, &options)
                .await
        }
    };
    tokio::pin!(request);
    let idle = tokio::time::sleep(idle_timeout);
    tokio::pin!(idle);
    let mut timed_out = false;
    let result = loop {
        tokio::select! {
            biased;
            () = &mut idle, if !modern && !timed_out => {
                // Cancel the silent call (the transport tells the server), then report it as a timeout.
                timed_out = true;
                deadline.signal.abort();
            }
            notification = notifications.recv(), if notifications_open => {
                let value = match notification {
                    Ok(value) => value,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        notifications_open = false;
                        continue;
                    }
                };
                let progress = value.get("params").unwrap_or(&Value::Null);
                if value.get("method").and_then(Value::as_str) == Some("notifications/progress")
                    && progress.get("progressToken") == Some(&json!(token))
                {
                    idle.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
                    report(progress)?;
                }
            }
            Some(progress) = engine_progress.recv() => {
                idle.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
                report(&progress)?;
            }
            result = &mut request => {
                if timed_out && !signal.is_aborted() {
                    let mut error = McpError::new(
                        crate::errors::McpErrorKind::Timeout,
                        format!(
                            "MCP tool {} timed out after {} ms without progress",
                            entry.tool,
                            idle_timeout.as_millis()
                        ),
                    );
                    error.phase = Some("request".into());
                    error.server_name = Some(entry.server.clone());
                    return Err(error);
                }
                // Progress the engine reported before settling is delivered before the result.
                while let Ok(progress) = engine_progress.try_recv() {
                    report(&progress)?;
                }
                // call.ts rethrows an McpMrtrError unchanged; only a non-MRTR outcome yields to the abort.
                if let Err(error) = &result
                    && crate::modern::errors::as_mcp_mrtr_error(error).is_some()
                {
                    break result?;
                }
                signal.check().map_err(|error| McpError::new(crate::errors::McpErrorKind::ToolExec, error.to_string()))?;
                break result?;
            }
        }
    };
    Ok(result)
}

/// `formatProgress`: `<label> progress <n>[/<total>][ <message>]`, trimmed.
pub fn format_progress(label: &str, progress: &Value) -> String {
    let total = progress
        .get("total")
        .map_or_else(String::new, |total| format!("/{total}"));
    let message = progress
        .get("message")
        .and_then(Value::as_str)
        .map_or_else(String::new, |message| format!(" {message}"));
    let counter = progress.get("progress").unwrap_or(&Value::Null);
    // A status-only update (an MCP task's status line, senpi#4376) carries no counter worth showing.
    let status_only = counter.as_f64() == Some(0.0)
        && progress.get("total").is_none()
        && progress.get("message").is_some();
    let counter = if status_only {
        String::new()
    } else {
        format!(" progress {counter}{total}")
    };
    format!("{label}{counter}{message}").trim().to_owned()
}
