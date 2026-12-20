//! Claude Code resources consumed by the native extension host, without OpenCode discovery.

use claude_code_compat_core as compat;
use maho_ext_api::{
    EventKind, EventResult, ExtensionApi, ExtensionFailure, McpServerDeclaration, McpTransport,
    ResourcesDiscoverResult, SendUserMessageOptions, UserMessageContent,
};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

pub struct NativeClaudeResources {
    pub commands: compat::CommandRecord,
    pub mcp_servers: BTreeMap<String, compat::McpServerConfig>,
    pub skill_paths: Vec<PathBuf>,
    /// Loading notes collected during discovery, logged at registration.
    pub notes: Vec<String>,
}

pub fn plugin_options(cwd: &Path, claude_dir: &Path) -> compat::PluginLoaderOptions {
    compat::PluginLoaderOptions {
        cwd: Some(cwd.to_owned()),
        claude_config_dir: Some(claude_dir.to_owned()),
        plugins_home_override: Some(claude_dir.join("plugins")),
        ..Default::default()
    }
}

impl NativeClaudeResources {
    pub fn load(cwd: &Path, home: &Path, claude_dir: &Path) -> std::io::Result<Self> {
        let plugins =
            compat::load_all_plugin_components_sync(Some(&plugin_options(cwd, claude_dir)))?;
        let mut notes = Vec::new();
        for error in &plugins.errors {
            notes.push(format!(
                "Claude plugin {}: {}",
                error.plugin_key, error.error
            ));
        }
        let mut commands = plugins.skills;
        commands.extend(plugins.commands);
        // Later scopes override earlier ones; retain argument hints for native completion.
        for (directory, scope) in [
            (claude_dir.join("commands"), compat::CommandScope::User),
            (cwd.join(".claude/commands"), compat::CommandScope::Project),
        ] {
            for command in
                compat::load_commands_from_dir(&directory, scope, &mut HashSet::new(), "")
            {
                commands.insert(command.name, command.definition);
            }
        }
        let mut mcp_servers = plugins.mcp_servers;
        mcp_servers.extend(
            compat::load_mcp_configs_sync(
                &[],
                &compat::McpLoaderOptions {
                    cwd: Some(cwd.to_owned()),
                    home_dir: Some(home.to_owned()),
                    claude_config_dir: Some(claude_dir.to_owned()),
                },
            )?
            .servers,
        );
        let mut skill_paths = vec![claude_dir.join("skills"), cwd.join(".claude/skills")];
        skill_paths.extend(
            plugins
                .plugins
                .into_iter()
                .filter_map(|plugin| plugin.skills_dir),
        );
        skill_paths.retain(|path| path.is_dir());
        Ok(Self {
            commands,
            mcp_servers,
            skill_paths,
            notes,
        })
    }

    pub fn register(self, api: &mut ExtensionApi) {
        for line in &self.notes {
            note(line);
        }
        let sender = Arc::new(ExtensionApi::new(
            api.registered.clone(),
            api.profile.clone(),
            api.events.clone(),
            api.runtime.clone(),
        ));
        for (name, command) in self.commands {
            let sender = sender.clone();
            api.register_command(
                &name,
                command.description,
                command.argument_hint,
                Arc::new(move |arguments, context| {
                    let prompt = command.template.replace("$ARGUMENTS", arguments);
                    let sender = sender.clone();
                    let agent = command.agent.clone();
                    let model = command.model.clone();
                    let subtask = command.subtask == Some(true);
                    Box::pin(async move {
                        if agent.is_some() || subtask {
                            let mut params = serde_json::json!({"prompt":prompt});
                            if let Some(agent) = agent {
                                params["subagent_type"] = agent.into();
                            }
                            if let Some(model) = model {
                                params["model"] = model.into();
                            }
                            let controller = maho_ai::utils::abort::AbortController::new();
                            if context
                                .signal
                                .as_ref()
                                .is_some_and(|signal| signal.is_aborted())
                            {
                                controller.abort(None);
                            }
                            let execution = sender.execute_tool(
                                "task",
                                params,
                                maho_ext_api::ExecuteToolOptions {
                                    signal: context.signal.as_ref().map(|_| controller.signal()),
                                    ..Default::default()
                                },
                            );
                            tokio::pin!(execution);
                            let mut aborted = context
                                .signal
                                .as_ref()
                                .is_some_and(|signal| signal.is_aborted());
                            let result = if let Some(signal) = &context.signal {
                                tokio::select! {
                                    biased;
                                    () = signal.cancelled() => {
                                        controller.abort(None);
                                        aborted = true;
                                        execution.await
                                    }
                                    result = &mut execution => result,
                                }
                            } else {
                                execution.await
                            };
                            // An aborted command posts no result: the task's own settlement is not the
                            // command's answer.
                            if aborted {
                                return Ok(());
                            }
                            result.map_err(|error| ExtensionFailure::new(error.to_string()))?;
                            return Ok(());
                        }
                        if let Some(selector) = model {
                            let (provider, id) = selector.split_once('/').ok_or_else(|| {
                                ExtensionFailure::new(format!(
                                    "Claude command model requires provider/model: {selector}"
                                ))
                            })?;
                            let model =
                                context.model_registry.find(provider, id).ok_or_else(|| {
                                    ExtensionFailure::new(format!(
                                        "Claude command model unavailable: {selector}"
                                    ))
                                })?;
                            // A session-only switch: the override never touches the saved default
                            // model in settings.json.
                            if !sender.set_session_model(model).await? {
                                return Err(ExtensionFailure::new(format!(
                                    "Claude command model rejected: {selector}"
                                )));
                            }
                        }
                        sender.send_user_message(
                            UserMessageContent::Text(prompt),
                            SendUserMessageOptions::default(),
                        )
                    })
                }),
            );
        }
        for (name, config) in self.mcp_servers {
            if let Err(error) = api.try_register_mcp_server(&name, mcp_declaration(config)) {
                note(&format!("Claude MCP {name}: {error}"));
            }
        }
        let skill_paths = self.skill_paths;
        api.on(
            EventKind::ResourcesDiscover,
            Arc::new(move |_, _| {
                let skill_paths = skill_paths
                    .iter()
                    .map(|path| path.to_string_lossy().into_owned().into())
                    .collect();
                Box::pin(async move {
                    Ok(EventResult::ResourcesDiscover(ResourcesDiscoverResult {
                        skill_paths,
                        ..Default::default()
                    }))
                })
            }),
        );
    }
}

pub fn register(
    api: &mut ExtensionApi,
    env: &BTreeMap<String, String>,
) -> Result<(), ExtensionFailure> {
    compat::clear_plugin_components_cache();
    let claude_dir = env
        .get("CLAUDE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(compat::shared::get_claude_config_dir);
    let home = env
        .get("HOME")
        .or_else(|| env.get("USERPROFILE"))
        .map(PathBuf::from)
        .or_else(|| claude_dir.parent().map(Path::to_owned))
        .unwrap_or_default();
    NativeClaudeResources::load(&api.cwd, &home, &claude_dir)
        .map_err(|error| ExtensionFailure::new(error.to_string()))?
        .register(api);
    Ok(())
}

/// Records a Claude-compat loading note in the debug log. These never reach stderr, which print
/// and RPC runs hand to the caller.
fn note(line: &str) {
    compat::shared::logger::log(line, None);
}

fn mcp_declaration(config: compat::McpServerConfig) -> McpServerDeclaration {
    match config {
        compat::McpServerConfig::Local {
            command,
            environment,
            enabled,
        } => {
            let mut command = command.into_iter();
            McpServerDeclaration {
                transport: Some(McpTransport::Stdio),
                command: command.next(),
                args: Some(command.collect()),
                env: environment,
                enabled: Some(enabled),
                ..Default::default()
            }
        }
        compat::McpServerConfig::Remote {
            url,
            headers,
            oauth,
            enabled,
        } => McpServerDeclaration {
            transport: Some(McpTransport::Http),
            url: Some(url),
            headers,
            enabled: Some(enabled),
            oauth: oauth.map(|oauth| maho_ext_api::McpOAuth {
                client_id: oauth.client_id,
                scopes: oauth.scopes,
                ..Default::default()
            }),
            ..Default::default()
        },
    }
}

#[cfg(test)]
#[path = "claude_compat_tests.rs"]
mod tests;
