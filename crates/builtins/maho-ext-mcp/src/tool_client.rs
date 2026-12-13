//! Port of senpi mcp/tool-client.ts: tool operations have an era-specific contract.
use crate::{
    errors::McpError,
    modern::{
        request::is_modern_mcp_client,
        tools::{call_modern_tool, list_modern_tools},
    },
    request_origin::McpRequestOptions,
    transport_sdk::McpClient,
};
use serde_json::{Map, Value};
use std::{sync::Arc, time::Duration};

/// The client remains the lifecycle/request owner, but legacy tool helpers never parse modern data.
pub async fn list_mcp_tools(
    client: &Arc<McpClient>,
    params: Value,
    timeout: Duration,
    options: &McpRequestOptions,
) -> Result<Map<String, Value>, McpError> {
    if !is_modern_mcp_client(client) {
        let raw = client
            .request_with_options("tools/list", params, timeout, options)
            .await?;
        return Ok(raw.as_object().cloned().unwrap_or_default());
    }
    list_modern_tools(client, params, timeout, options).await
}

pub async fn call_mcp_tool_request(
    client: &Arc<McpClient>,
    params: Value,
    output_schema: Option<&Value>,
    timeout: Duration,
    options: &McpRequestOptions,
) -> Result<Map<String, Value>, McpError> {
    if !is_modern_mcp_client(client) {
        // Upstream `callMcpToolRequest`: a legacy `-32042` (URL elicitation required) is answered with the
        // registered consenter's tool result; anything else keeps the original error.
        match client
            .request_with_options("tools/call", params, timeout, options)
            .await
        {
            Ok(raw) => return Ok(raw.as_object().cloned().unwrap_or_default()),
            Err(error) => {
                let Some(cause) = error.cause.as_deref() else {
                    return Err(error);
                };
                if cause.get("code").and_then(Value::as_i64)
                    != Some(crate::elicitation::URL_ELICITATION_REQUIRED)
                {
                    return Err(error);
                }
                let Some(consent) = crate::elicitation::legacy_url_consent(client) else {
                    return Err(error);
                };
                let Some(entries) = cause
                    .get("data")
                    .and_then(|data| data.get("elicitations"))
                    .and_then(Value::as_array)
                    .filter(|entries| !entries.is_empty())
                else {
                    return Err(error);
                };
                let label = error
                    .server_name
                    .clone()
                    .unwrap_or_else(|| client.server.clone());
                let opener = crate::auth::challenge_login::system_browser_opener();
                match crate::elicitation::answer_url_elicitation_required_with(
                    &consent, cause, entries, &label, &opener,
                )
                .await
                {
                    Some(answered) => {
                        return answered.as_object().cloned().ok_or_else(|| {
                            McpError::new(
                                crate::errors::McpErrorKind::ToolExec,
                                "the URL consent answer is not an object",
                            )
                        });
                    }
                    None => return Err(error),
                }
            }
        }
    }
    call_modern_tool(client, params, output_schema, timeout, options).await
}
