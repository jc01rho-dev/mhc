use crate::connection::ServerConnection;
use maho_ext_api::{ExtensionApi, ExtensionUi, ExtensionUiDialogOptions, NotificationType};
use serde_json::{Map, Value, json};
use std::{collections::BTreeSet, sync::Arc, time::Duration};

#[derive(Clone)]
pub struct McpPromptServer {
    pub server: String,
    pub connection: Arc<ServerConnection>,
    pub request_timeout: Duration,
    pub prompts: Vec<Value>,
    pub request_origin: Option<crate::request_origin::McpRequestOriginFactory>,
    pub ensure_fresh: Option<crate::catalog::McpCatalogCallback>,
    pub bind_presentation: Option<crate::service_register::McpBindPresentation>,
}
/// The live prompt catalog (upstream `getMcpPromptServers`), published by the service after each completed
/// catalog generation and read by a command handler when it runs, so the handler uses the prompt the server
/// offers now rather than the one it was registered with (senpi#7249).
pub type PromptServersHandle = Arc<std::sync::Mutex<Vec<McpPromptServer>>>;
/// The server and prompt a command should use now, from the live catalog: a server the catalog no longer
/// lists and a prompt it no longer offers are both `None`, and the command reports that instead of calling
/// `prompts/get` (upstream `livePrompt`).
fn live_prompt<'a>(
    servers: &'a [McpPromptServer],
    server_name: &str,
    prompt_name: &str,
) -> Option<(&'a McpPromptServer, &'a Value)> {
    let server = servers.iter().find(|server| server.server == server_name)?;
    let prompt = server
        .prompts
        .iter()
        .find(|prompt| prompt.get("name").and_then(Value::as_str) == Some(prompt_name))?;
    Some((server, prompt))
}
pub fn register_mcp_prompt_commands(
    api: &mut ExtensionApi,
    servers: &[McpPromptServer],
    registered: &mut BTreeSet<String>,
    live: &PromptServersHandle,
) -> Vec<String> {
    let mut added = Vec::new();
    for server in servers {
        for prompt in &server.prompts {
            let Some(name) = prompt.get("name").and_then(Value::as_str) else {
                continue;
            };
            let command = format!("mcp:{}:{name}", server.server);
            if !registered.insert(command.clone()) {
                continue;
            }
            added.push(command.clone());
            let description = prompt
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("MCP prompt {name} from {}", server.server));
            let server = server.clone();
            let name = name.to_owned();
            let live = live.clone();
            api.register_command(
                &command,
                Some(description),
                None,
                Arc::new(move |_, ctx| {
                    let server = server.clone();
                    let name = name.clone();
                    let live = live.clone();
                    Box::pin(async move {
                        // Resolve the prompt from the live catalog: a prompt the server stopped offering keeps
                        // its command name (commands cannot be unregistered) and says so instead of calling
                        // `prompts/get` (senpi#7249).
                        let snapshot = live
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        let server_present = snapshot
                            .iter()
                            .any(|candidate| candidate.server == server.server);
                        let Some((live_server, live_entry)) =
                            live_prompt(&snapshot, &server.server, &name)
                                .map(|(server, prompt)| (server.clone(), prompt.clone()))
                        else {
                            let message = if server_present {
                                format!(
                                    "MCP prompt {name} is no longer offered by {}.",
                                    server.server
                                )
                            } else {
                                format!(
                                    "MCP prompt {name} is unavailable: server {} is not connected.",
                                    server.server
                                )
                            };
                            ctx.ui.notify(&message, NotificationType::Warning);
                            return Ok(());
                        };
                        let server = live_server;
                        let prompt = live_entry;
                        if let Some(bind) = &server.bind_presentation {
                            bind(&ctx.ui);
                        }
                        // Refresh the connection/catalog before reading the current argument list, so a
                        // catalog update made by `ensure_fresh` is reflected in the arguments collected.
                        if server.request_origin.is_some() {
                            if let Err(error) = crate::health::ensure_mcp_tool_call_connection(
                                &server.connection,
                                server.ensure_fresh.as_ref(),
                            )
                            .await
                            {
                                ctx.ui.notify(
                                    &format!("MCP prompt {name} failed: {error}"),
                                    NotificationType::Error,
                                );
                                return Ok(());
                            }
                        }
                        // Re-read the live catalog after the refresh so the argument list is current.
                        let snapshot = live
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        let server_present = snapshot
                            .iter()
                            .any(|candidate| candidate.server == server.server);
                        let Some((live_server, live_entry)) =
                            live_prompt(&snapshot, &server.server, &name)
                                .map(|(server, prompt)| (server.clone(), prompt.clone()))
                        else {
                            let message = if server_present {
                                format!(
                                    "MCP prompt {name} is no longer offered by {}.",
                                    server.server
                                )
                            } else {
                                format!(
                                    "MCP prompt {name} is unavailable: server {} is not connected.",
                                    server.server
                                )
                            };
                            ctx.ui.notify(&message, NotificationType::Warning);
                            return Ok(());
                        };
                        let server = live_server;
                        let prompt = live_entry;
                        let args = prompt
                            .get("arguments")
                            .and_then(Value::as_array)
                            .map_or(&[][..], Vec::as_slice);
                        let Some(collected) = collect_prompt_arguments(args, ctx.ui.as_ref()).await
                        else {
                            return Ok(());
                        };
                        let result = async {
                            let options = crate::request_origin::mcp_request_options(
                                server.request_origin.as_ref().and_then(|origin| origin()),
                                None,
                            );
                            server
                                .connection
                                .client()?
                                .request_with_options(
                                    "prompts/get",
                                    json!({"name":name,"arguments":collected}),
                                    server.request_timeout,
                                    &options,
                                )
                                .await
                        }
                        .await;
                        match result {
                            Ok(result) => ctx.ui.set_editor_text(&flatten_prompt_messages(
                                result
                                    .get("messages")
                                    .and_then(Value::as_array)
                                    .map_or(&[], Vec::as_slice),
                            )),
                            Err(error) => ctx.ui.notify(
                                &format!("MCP prompt {name} failed: {error}"),
                                NotificationType::Error,
                            ),
                        }
                        Ok(())
                    })
                }),
            );
        }
    }
    added
}
pub async fn collect_prompt_arguments(
    declared: &[Value],
    ui: &dyn ExtensionUi,
) -> Option<Map<String, Value>> {
    let mut collected = Map::new();
    for argument in declared {
        let name = argument.get("name").and_then(Value::as_str).unwrap_or("");
        let required = argument.get("required") == Some(&Value::Bool(true));
        let title = format!("{name}{}", if required { "" } else { " (optional)" });
        let value = ui
            .input(
                &title,
                argument.get("description").and_then(Value::as_str),
                ExtensionUiDialogOptions::default(),
            )
            .await;
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            collected.insert(name.into(), json!(value));
        } else if required {
            ui.notify(
                &format!("MCP prompt cancelled: required argument '{name}' not provided."),
                NotificationType::Warning,
            );
            return None;
        }
    }
    Some(collected)
}
pub fn flatten_prompt_messages(messages: &[Value]) -> String {
    messages
        .iter()
        .map(|message| {
            let content = message.get("content").unwrap_or(&Value::Null);
            let text = content
                .get("text")
                .and_then(Value::as_str)
                .map_or_else(|| content.to_string(), str::to_owned);
            if messages.len() > 1 {
                format!(
                    "{}: {text}",
                    message.get("role").and_then(Value::as_str).unwrap_or("")
                )
            } else {
                text
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}
