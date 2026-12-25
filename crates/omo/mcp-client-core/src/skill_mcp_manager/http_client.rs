//! Port of `packages/mcp-client-core/src/skill-mcp-manager/http-client.ts`.

use super::types::{McpClient, SkillMcpClientInfo};
use serde_json::Value;
use std::sync::{Arc, Mutex};
pub async fn create_http_client(
    info: &SkillMcpClientInfo,
    config: &Value,
) -> super::Result<Arc<McpClient>> {
    let url = config["url"].as_str().ok_or_else(|| {
        format!(
            "MCP server {:?} is configured for HTTP but missing 'url' field.",
            info.server_name
        )
    })?;
    let url = url.parse().map_err(|_| {
        format!(
            "MCP server {:?} has invalid URL: {}",
            info.server_name,
            super::oauth_compat::redact_url(url)
        )
    })?;
    let headers = config
        .get("headers")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let spec = maho_ext_mcp::transport_sdk::McpTransportSpec::Http { url, headers };
    let logger = maho_ext_mcp::log::McpLogger::new(
        &info.server_name,
        &std::env::temp_dir().join("omo-mcp-logs"),
        None,
    )
    .map_err(|e| e.to_string())?;
    let logger = Arc::new(Mutex::new(logger));
    let skill_sse = config["type"] == "sse";
    let mut auth = None;
    if config.get("oauth").is_some() {
        use maho_ext_mcp::auth::{
            oauth_provider::McpOAuthProvider, oauth_refresh::McpRefreshManager,
            token_store::McpTokenStore,
        };
        let root = super::env_grants_store::resolve_grants_store_path(None)
            .parent()
            .expect("config directory")
            .to_path_buf();
        let url = config["url"].as_str().expect("validated HTTP URL");
        let mut provider = McpOAuthProvider::new(McpTokenStore::new(&root, &info.server_name, url));
        provider.client_id = config["oauth"]["clientId"].as_str().map(str::to_owned);
        provider.scopes = config["oauth"]["scopes"].as_array().map(|scopes| {
            scopes
                .iter()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect()
        });
        let http = maho_support::http::client();
        let refresh = Arc::new(McpRefreshManager::new(Arc::new(provider), http));
        let authorized = match refresh.ensure_fresh().await {
            Ok(Some(_)) => true,
            Ok(None) => {
                if let Err(error) = login(info, config, &root).await {
                    eprintln!(
                        "MCP OAuth login fallback: {}",
                        super::error_redaction::redact_error(&error)
                    );
                    false
                } else {
                    true
                }
            }
            Err(error) => {
                eprintln!(
                    "MCP OAuth refresh fallback: {}",
                    super::error_redaction::redact_error(&error.to_string())
                );
                if let Err(error) = login(info, config, &root).await {
                    eprintln!(
                        "MCP OAuth login fallback: {}",
                        super::error_redaction::redact_error(&error)
                    );
                    false
                } else {
                    true
                }
            }
        };
        if authorized {
            auth = Some(refresh);
        }
    }
    // Only the legacy fallback needs this client; a modern negotiation builds its own transport.
    let spawn = || async {
        let client = if skill_sse {
            McpClient::materialize_sse(&info.server_name, &spec, logger.clone()).await
        } else {
            McpClient::materialize(&info.server_name, &spec, logger.clone()).await
        }?;
        if let Some(refresh) = &auth {
            client.set_auth(refresh.clone()).await;
        }
        Ok::<_, maho_ext_mcp::errors::McpError>(client)
    };
    super::protocol_transport::materialize(
        maho_ext_mcp::modern::dispatch::NegotiationInputs {
            spec: &spec,
            skill_sse,
            logger: logger.clone(),
            auth: auth.clone(),
            ui: None,
            readiness: None,
            elicitation_enabled: false,
            era: None,
            log_level: None,
        },
        &info.server_name,
        spawn,
    )
    .await
    .map_err(|error| error.to_string())
}
pub(super) async fn login(
    info: &SkillMcpClientInfo,
    config: &Value,
    root: &std::path::Path,
) -> super::Result<()> {
    use maho_ext_mcp::config_schema::{McpServerConfig, OAuthConfig, Transport};
    let oauth: OAuthConfig =
        serde_json::from_value(config["oauth"].clone()).map_err(|e| e.to_string())?;
    let server = McpServerConfig {
        transport: Some(Transport::Http),
        url: config["url"].as_str().map(str::to_owned),
        oauth: Some(oauth),
        ..Default::default()
    };
    super::oauth_compat::forced_interactive_login(
        &info.server_name,
        &server,
        root,
        &maho_support::http::client(),
    )
    .await
    .map_err(|e| e.to_string())
}
