//! Port of senpi mcp/modern/dispatch.ts: dual-era materialization.
use super::{
    era::{EraOutcome, ProbeHttpRequest, probe_http_era},
    era_memory::{McpEra, McpEraMode, McpEraSelection, select_era_mode},
    http_fetch::modern_http_fetch,
    stdio_probe::{StdioProbeResult, probe_stdio_transport, stdio_probe_window},
    transport::ModernHttpTransport,
};
use crate::{
    errors::{McpError, McpErrorKind},
    log::McpLogger,
    transport_sdk::{McpClient, McpTransportSpec, mcp_client_info, mcp_probe_options_with_level},
};
use serde_json::json;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

/// What the connection factory hands dispatch (upstream `MaterializeMcpTransportOptions`).
pub struct NegotiationInputs<'a> {
    pub spec: &'a McpTransportSpec,
    pub skill_sse: bool,
    pub logger: Arc<Mutex<McpLogger>>,
    pub auth: Option<Arc<crate::auth::oauth_refresh::McpRefreshManager>>,
    pub ui: Option<Arc<dyn maho_ext_api::ExtensionUi>>,
    /// The connection's readiness provider (a pooled connection's lease aggregate).
    pub readiness: Option<crate::elicitation::McpFormReadiness>,
    pub elicitation_enabled: bool,
    /// The server's `protocol` setting and its owner's remembered era (D-36); `None` probes as `auto` and remembers
    /// nothing.
    pub era: Option<McpEraSelection>,
    /// The configured log level, carried on requests to a server that declares `logging` (senpi#7883).
    pub log_level: Option<String>,
}

/// Longest a silently probed child gets to answer `initialize` before it is restarted without a probe (D-35).
pub const SILENT_INITIALIZE_MS: u64 = 5_000;

/// Upstream `modernRequired`: a modern connect that cannot complete discovery fails, and a remembered modern era is
/// dropped so the next connect probes.
fn modern_required(
    era: Option<&McpEraSelection>,
    server: &str,
    reason: &str,
    cause: Option<String>,
) -> McpError {
    if let Some(memory) = era.and_then(McpEraSelection::remembering) {
        memory.forget();
    }
    let setting =
        if era.is_some_and(|era| era.protocol == crate::config_schema::ProtocolSetting::Modern) {
            "protocol \"2026-07-28\" requires the 2026-07-28 revision"
        } else {
            "the server stopped speaking the modern revision it used before"
        };
    connect_error(
        server,
        format!("MCP server {server}: {setting}; {reason}"),
        cause,
    )
}

/// Replaces a probed child that is unusable for the legacy handshake with a fresh, unprobed process.
async fn restart_unprobed<F, Fut>(
    client: Arc<McpClient>,
    inputs: &NegotiationInputs<'_>,
    materialize: &F,
) -> Result<Arc<McpClient>, McpError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<Arc<McpClient>, McpError>>,
{
    // Kill the probed tree outright: a silent child may ignore a graceful stdin close for seconds.
    if let Some(root) = &client.root_process {
        crate::process_tree::reap_process_tree(
            root,
            Duration::from_millis(200),
            Duration::from_millis(200),
        )
        .await;
    }
    let _ = client.close().await;
    let fresh = materialize().await?;
    super::client::create_mcp_request_client(
        &fresh,
        inputs.ui.as_ref(),
        inputs.readiness.as_ref(),
        inputs.elicitation_enabled,
    );
    fresh
        .protocol
        .legacy
        .store(true, std::sync::atomic::Ordering::Release);
    fresh.protocol.resolve_stdio_diagnostics(false);
    Ok(fresh)
}

fn connect_error(server: &str, message: String, cause: Option<String>) -> McpError {
    let mut error = McpError::new(McpErrorKind::Connect, message);
    error.phase = Some("connect".into());
    error.server_name = Some(server.into());
    error.cause = cause.map(|cause| Box::new(json!({"message": cause})));
    error
}

fn log_version(
    logger: &Arc<Mutex<McpLogger>>,
    server: &str,
    modern: Option<&str>,
    sdk: Option<&str>,
) {
    let era = if modern.is_some() { "modern" } else { "legacy" };
    let version = modern.or(sdk).unwrap_or("unknown");
    let _ = logger
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .log(
            "info",
            &format!("MCP server {server} negotiated: era={era} version={version}"),
            None,
            None,
        );
}

/// HTTP: probe first and build a modern client with no legacy traffic, else fall back. Stdio: spawn, probe the
/// started child, and restart it for the legacy handshake only when the probe left it unusable.
pub async fn materialize_negotiated_transport<F, Fut>(
    inputs: NegotiationInputs<'_>,
    server_name: &str,
    timeout: Duration,
    materialize: F,
) -> Result<Arc<McpClient>, McpError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<Arc<McpClient>, McpError>>,
{
    let options = mcp_probe_options_with_level(inputs.log_level.clone());
    let era = inputs.era.as_ref();
    let mode = era.map_or(McpEraMode::Auto, select_era_mode);
    let remembers = era.and_then(McpEraSelection::remembering);
    // `Modern` mode comes from the explicit `protocol` setting, which requires modern, or from a remembered modern
    // era under `auto`, which is only a hint: what discovery cannot confirm is then handled as `auto` would, and the
    // hint is dropped.
    let remembered_modern = mode == McpEraMode::Modern && remembers.is_some();
    if let McpTransportSpec::Http { url, headers } = inputs.spec {
        let fetch = |_url: url::Url, request: ProbeHttpRequest| {
            modern_http_fetch(inputs.spec, inputs.auth.as_ref(), request, timeout, true)
        };
        // An explicit skill SSE URL is an EventSource, not a streamable HTTP discovery endpoint; `legacy` starts
        // with `initialize`.
        let outcome = if inputs.skill_sse || mode == McpEraMode::Legacy {
            None
        } else {
            Some(probe_http_era(url, fetch, &options).await?)
        };
        match outcome {
            Some(EraOutcome::Modern {
                version,
                discovery,
                error,
                ..
            }) => {
                let Some(discovery) = discovery else {
                    let detail = error.map_or_else(String::new, |error| error.message);
                    return Err(connect_error(
                        server_name,
                        format!("MCP server {server_name} modern discovery failed: {detail}"),
                        None,
                    ));
                };
                let client = materialize().await?;
                super::client::create_mcp_request_client(
                    &client,
                    inputs.ui.as_ref(),
                    inputs.readiness.as_ref(),
                    inputs.elicitation_enabled,
                );
                let warn_logger = inputs.logger.clone();
                let mut configured = headers.clone();
                super::http_fetch::strip_protocol_headers(&mut configured);
                let transport = ModernHttpTransport::new(
                    server_name,
                    url.clone(),
                    configured,
                    mcp_client_info(),
                    json!({}),
                    version.clone(),
                    // senpi#7883: only a server that declares `logging` is asked for its messages.
                    super::era::declared_log_level(&discovery, inputs.log_level.clone()),
                    inputs.auth.clone(),
                    Arc::new(move |message: &str| {
                        let _ = warn_logger
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .log("warning", message, None, None);
                    }),
                )?;
                // A server that declares `logging` is asked, per request, for its messages at the configured level.
                client.speak_modern_with_log_level(
                    &discovery,
                    &version,
                    Some(transport),
                    inputs.log_level.clone(),
                )?;
                if let Some(memory) = remembers {
                    memory.remember(McpEra::Modern(version.clone()));
                }
                log_version(&inputs.logger, server_name, Some(&version), None);
                return Ok(client);
            }
            Some(EraOutcome::Indeterminate {
                reason,
                action,
                modern_era,
                cause,
                ..
            }) if modern_era || reason == "invalid-discovery" => {
                return Err(connect_error(
                    server_name,
                    format!("MCP server {server_name}: {reason}. {action}"),
                    cause,
                ));
            }
            // An explicit modern setting fails on a discovery that cannot be completed, except an auth challenge
            // (401/403), which is an authentication problem and keeps its legacy diagnostics below.
            Some(EraOutcome::Indeterminate {
                reason,
                cause,
                status,
                ..
            }) if mode == McpEraMode::Modern
                && !remembered_modern
                && !matches!(status, Some(401 | 403)) =>
            {
                return Err(modern_required(era, server_name, &reason, cause));
            }
            Some(EraOutcome::LegacyFallback { .. }) if mode == McpEraMode::Modern => {
                return Err(modern_required(
                    era,
                    server_name,
                    "discovery found a legacy server",
                    None,
                ));
            }
            // Unknown endpoints (including legacy session-required 404s and auth challenges) retain legacy diagnostics.
            // A remembered modern era that discovery could not confirm (an auth challenge, a transport or status
            // failure) is dropped here and the connect proceeds as `auto`.
            _ => {
                if remembered_modern && let Some(memory) = remembers {
                    memory.forget();
                }
            }
        }
        let client = materialize().await?;
        super::client::create_mcp_request_client(
            &client,
            inputs.ui.as_ref(),
            inputs.readiness.as_ref(),
            inputs.elicitation_enabled,
        );
        client
            .protocol
            .legacy
            .store(true, std::sync::atomic::Ordering::Release);
        return Ok(client);
    }
    let client = materialize().await?;
    super::client::create_mcp_request_client(
        &client,
        inputs.ui.as_ref(),
        inputs.readiness.as_ref(),
        inputs.elicitation_enabled,
    );
    if mode == McpEraMode::Legacy {
        client
            .protocol
            .legacy
            .store(true, std::sync::atomic::Ordering::Release);
        client.protocol.resolve_stdio_diagnostics(false);
        return Ok(client);
    }
    // A modern stdio child is detected when it starts, before its local initialize answer sets the version.
    match probe_stdio_transport(
        &client,
        &options,
        &inputs.logger,
        timeout,
        server_name,
        None,
    )
    .await?
    {
        StdioProbeResult::Modern(version) => {
            client.protocol.resolve_stdio_diagnostics(true);
            if let Some(memory) = remembers {
                memory.remember(McpEra::Modern(version.clone()));
            }
            log_version(&inputs.logger, server_name, Some(&version), None);
            Ok(client)
        }
        // A remembered modern child that stays silent after the probe (a cold start, a slow renew) is not refused: its
        // memory is dropped below and it takes the `auto` silent path.
        probed @ (StdioProbeResult::Legacy { .. } | StdioProbeResult::Restart)
            if mode == McpEraMode::Modern
                && !(remembered_modern
                    && probed == (StdioProbeResult::Legacy { silent: true })) =>
        {
            // A silent child may ignore a graceful stdin close for seconds: kill its tree first.
            if let Some(root) = &client.root_process {
                crate::process_tree::reap_process_tree(
                    root,
                    Duration::from_millis(200),
                    Duration::from_millis(200),
                )
                .await;
            }
            let _ = client.close().await;
            let reason = if probed == (StdioProbeResult::Legacy { silent: true }) {
                "no discovery answer in time"
            } else {
                "discovery found a legacy server"
            };
            let mut error = modern_required(era, server_name, reason, None);
            error.phase = Some("modern-stdio".into());
            Err(error)
        }
        StdioProbeResult::Legacy { silent: true } => {
            if remembered_modern && let Some(memory) = remembers {
                memory.forget();
            }
            // A legacy server that went silent for good after the probe never answers; restart it once, unprobed.
            let window = stdio_probe_window(timeout, None);
            let wait =
                Duration::from_millis(SILENT_INITIALIZE_MS).min(timeout.saturating_sub(window) / 2);
            if client.initialize_within(wait).await {
                return Ok(client);
            }
            let _ = inputs
                .logger
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .log(
                    "info",
                    &format!(
                        "MCP server {server_name}: no initialize answer after a silent probe; restarting it without a probe"
                    ),
                    None,
                    None,
                );
            remember_unprobed(remembers);
            restart_unprobed(client, &inputs, &materialize).await
        }
        StdioProbeResult::Legacy { silent } => {
            // stdio-probe.ts: a silent child is classified by its initialize reply (late discovery may still
            // upgrade it); only a clean non-modern answer is legacy now.
            if !silent {
                client
                    .protocol
                    .legacy
                    .store(true, std::sync::atomic::Ordering::Release);
                client.protocol.resolve_stdio_diagnostics(false);
            }
            Ok(client)
        }
        StdioProbeResult::Restart => {
            remember_unprobed(remembers);
            restart_unprobed(client, &inputs, &materialize).await
        }
    }
}

/// The fresh process of a restart is not probed, and neither is the next connect: otherwise each reconnect of a
/// crashing server would probe it again and start it twice (senpi#4377).
fn remember_unprobed(remembers: Option<&super::era_memory::McpEraMemory>) {
    if let Some(memory) = remembers {
        memory.remember(McpEra::Legacy);
    }
}

/// Logged after `initialize` for legacy connections (upstream `logVersion` on `setProtocolVersion`).
pub fn log_negotiated_version(
    client: &McpClient,
    logger: &Arc<Mutex<McpLogger>>,
    server_name: &str,
) {
    if client.modern_route().is_some() {
        return;
    }
    log_version(
        logger,
        server_name,
        None,
        client.negotiated_version().as_deref(),
    );
}
