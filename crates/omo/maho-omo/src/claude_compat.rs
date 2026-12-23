//! Claude Code resources consumed by the native extension host, without OpenCode discovery.

use claude_code_compat_core as compat;
use maho_ext_api::{
    EventKind, EventResult, ExtensionApi, ExtensionContext, ExtensionFailure, McpServerDeclaration,
    McpTransport, NotificationType, ResourcesDiscoverResult, SendUserMessageOptions,
    UserMessageContent,
};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

pub struct NativeClaudeResources {
    pub commands: compat::CommandRecord,
    pub mcp_servers: BTreeMap<String, compat::McpServerConfig>,
    pub skill_paths: Vec<PathBuf>,
    /// Loading notes collected during discovery, logged at registration.
    pub notes: Vec<String>,
    /// Where loading notes go; `None` is the Claude-compat debug log file.
    pub debug_log: Option<DebugLog>,
    /// The one-turn model overrides this extension has applied and not yet reverted.
    pub overrides: ModelOverrides,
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
            debug_log: None,
            overrides: ModelOverrides::default(),
        })
    }

    pub fn register(self, api: &mut ExtensionApi) {
        let debug_log = self.debug_log.clone();
        for line in &self.notes {
            note(debug_log.as_ref(), line);
        }
        let overrides = Arc::new(self.overrides);
        let sender = Arc::new(ExtensionApi::new(
            api.registered.clone(),
            api.profile.clone(),
            api.events.clone(),
            api.runtime.clone(),
        ));
        for (name, command) in self.commands {
            let sender = sender.clone();
            let overrides = Arc::clone(&overrides);
            api.register_command(
                &name,
                command.description,
                command.argument_hint,
                Arc::new(move |arguments, context| {
                    let prompt = command.template.replace("$ARGUMENTS", arguments);
                    let sender = sender.clone();
                    let overrides = Arc::clone(&overrides);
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
                            let mut aborted = context
                                .signal
                                .as_ref()
                                .is_some_and(|signal| signal.is_aborted());
                            // The abort watcher has to run while the task is in flight: a command future that is
                            // not polled cannot observe the context signal, so the watcher drives the controller
                            // independently and the execution is only awaited once.
                            let signal = context.signal.clone();
                            let watcher_controller = controller.clone();
                            let (abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<()>();
                            let watcher = AbortWatcher(signal.map(|signal| {
                                tokio::spawn(async move {
                                    signal.cancelled().await;
                                    watcher_controller.abort(None);
                                    let _ = abort_tx.send(());
                                })
                            }));
                            let result = sender
                                .execute_tool(
                                    "task",
                                    params,
                                    maho_ext_api::ExecuteToolOptions {
                                        signal: Some(controller.signal()),
                                        ..Default::default()
                                    },
                                )
                                .await;
                            // Dropping the guard aborts the watcher, so a command future dropped
                            // mid-flight cannot leak the task until the context signal fires.
                            drop(watcher);
                            // A signal that aborted while the execution was finishing still counts as an abort.
                            if abort_rx.try_recv().is_ok()
                                || context
                                    .signal
                                    .as_ref()
                                    .is_some_and(|signal| signal.is_aborted())
                            {
                                aborted = true;
                            }
                            // An aborted command posts no result: the task's own settlement is not the
                            // command's answer.
                            if aborted {
                                return Ok(());
                            }
                            result.map_err(|error| ExtensionFailure::new(error.to_string()))?;
                            return Ok(());
                        }
                        // The token of the override this command installs, if any: a failed send
                        // may only revert what this call installed.
                        let mut override_token = None;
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
                            // The override must cover exactly the turn this command starts, so wait
                            // for the previous turn to end before switching.
                            context.wait_for_idle().await;
                            let current = context
                                .current_model()
                                .ok()
                                .flatten()
                                .map(|model| model_ref(&model));
                            // A session-only switch: the override and its revert never touch the
                            // saved default model in settings.json.
                            if !sender.set_session_model(model).await? {
                                return Err(ExtensionFailure::new(format!(
                                    "Claude command model rejected: {selector}"
                                )));
                            }
                            let applied = format!("{provider}/{id}");
                            let token = overrides.fresh_token();
                            let pending = current
                                .as_ref()
                                .filter(|previous| **previous != applied)
                                .map(|previous| PendingRevert {
                                    previous: previous.clone(),
                                    applied: applied.clone(),
                                    token,
                                });
                            overrides.set(pending, current.as_deref());
                            override_token = Some(token);
                        }
                        if let Err(error) = sender.send_user_message(
                            UserMessageContent::Text(prompt),
                            SendUserMessageOptions::default(),
                        ) {
                            // No turn starts, so nothing would settle to revert on: revert the
                            // override this command installed, and only that one - a pending entry
                            // another turn owns must stay for its own settlement.
                            if let Some(token) = override_token {
                                overrides.settle_owned(&sender, context, token).await;
                            }
                            return Err(error);
                        }
                        Ok(())
                    })
                }),
            );
        }
        for (name, config) in self.mcp_servers {
            if let Err(error) = api.try_register_mcp_server(&name, mcp_declaration(config)) {
                note(debug_log.as_ref(), &format!("Claude MCP {name}: {error}"));
            }
        }
        // The turn a command started settled (done, aborted or failed): switch back to the model
        // that was active before the command.
        let settle_api = Arc::clone(&sender);
        let settle_overrides = Arc::clone(&overrides);
        api.on(
            EventKind::AgentSettled,
            Arc::new(move |_, context| {
                let api = Arc::clone(&settle_api);
                let overrides = Arc::clone(&settle_overrides);
                Box::pin(async move {
                    overrides.settle(&api, context).await;
                    Ok(EventResult::None)
                })
            }),
        );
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

/// Where Claude-compat loading notes are recorded. Production appends to the Claude-compat debug
/// log; tests inject their own in-memory sink so they never read a process-wide log another test
/// may be writing.
#[derive(Clone, Debug)]
pub struct DebugLog {
    notes: Arc<Mutex<Vec<String>>>,
}

impl DebugLog {
    /// An in-memory sink: one entry per note, never flushed anywhere.
    pub fn in_memory(notes: Arc<Mutex<Vec<String>>>) -> Self {
        Self { notes }
    }
}

/// Records a Claude-compat loading note in the debug log. These never reach stderr, which print
/// and RPC runs hand to the caller.
fn note(debug_log: Option<&DebugLog>, line: &str) {
    let text = format!("claude-compat: {line}");
    match debug_log {
        Some(sink) => sink
            .notes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(text),
        None => compat::shared::logger::log(&text, None),
    }
}

/// `provider/id` of a model, the form a Claude command's `model` key resolves to.
fn model_ref(model: &maho_ai::model::Model) -> String {
    format!("{}/{}", model.provider, model.id)
}

/// A one-turn model override that has been applied and still owes a revert.
///
/// `token` identifies the call that installed the entry: only that call may revert it out of
/// band, when its own message send fails before a turn starts.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingRevert {
    previous: String,
    applied: String,
    token: u64,
}

/// The model to restore when the turn a command started settles.
///
/// The override must cover exactly the turn its command starts, so the revert waits for that turn
/// to settle (done, aborted or failed) instead of running when the handler returns.
#[derive(Debug, Default)]
pub struct ModelOverrides {
    pending: Mutex<Option<PendingRevert>>,
    next_token: AtomicU64,
}

impl ModelOverrides {
    /// A fresh token that identifies one installed override.
    fn fresh_token(&self) -> u64 {
        self.next_token.fetch_add(1, Ordering::Relaxed)
    }

    /// Installs the override this command applied.
    ///
    /// A command that starts where a pending override left off (the current model is that
    /// entry's applied model) continues its chain: the entry keeps the oldest `previous`, so
    /// the session returns to the model it had before either override, and selecting that
    /// original model clears the entry instead. An entry another command owns is never
    /// consumed here.
    fn set(&self, new: Option<PendingRevert>, current: Option<&str>) {
        let mut slot = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let pending = slot.take();
        let follows_pending = pending
            .as_ref()
            .is_some_and(|pending| current == Some(pending.applied.as_str()));
        let entry = match (new, pending) {
            // This command switched to no other model: an entry whose applied model is still
            // the current one belongs to another turn and stays as it is.
            (None, pending) if follows_pending => pending,
            (None, _) => None,
            (Some(new), Some(pending)) if follows_pending => {
                if new.applied == pending.previous {
                    None // the session is already back where the chain started
                } else {
                    Some(PendingRevert {
                        previous: pending.previous,
                        applied: new.applied,
                        token: new.token,
                    })
                }
            }
            (Some(new), _) => Some(new),
        };
        *slot = entry;
    }

    fn take(&self) -> Option<PendingRevert> {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// The turn settled (done, aborted or failed): switch back unless the user picked another
    /// model meanwhile, which the override must not undo.
    async fn settle(&self, api: &ExtensionApi, context: &ExtensionContext) {
        Self::revert(self.take(), api, context).await;
    }

    /// This command's own send failed: revert only the override this call installed.
    async fn settle_owned(&self, api: &ExtensionApi, context: &ExtensionContext, token: u64) {
        let pending = {
            let mut slot = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            if slot.as_ref().map(|pending| pending.token).as_ref() != Some(&token) {
                return;
            }
            slot.take()
        };
        Self::revert(pending, api, context).await;
    }

    async fn revert(
        pending: Option<PendingRevert>,
        api: &ExtensionApi,
        context: &ExtensionContext,
    ) {
        let Some(pending) = pending else {
            return;
        };
        if context
            .current_model()
            .ok()
            .flatten()
            .as_ref()
            .map(model_ref)
            .as_deref()
            != Some(pending.applied.as_str())
        {
            return;
        }
        let Some((provider, id)) = pending.previous.split_once('/') else {
            return;
        };
        let Some(model) = context.model_registry.find(provider, id) else {
            context.ui.notify(
                &format!("Could not switch back to {}", pending.previous),
                NotificationType::Warning,
            );
            return;
        };
        // The revert is session-only too: the saved default model never changes.
        match api.set_session_model(model).await {
            Ok(true) => {}
            Ok(false) => context.ui.notify(
                &format!("Could not switch back to {}", pending.previous),
                NotificationType::Warning,
            ),
            Err(error) => context.ui.notify(
                &format!(
                    "Could not switch back to {}: {}",
                    pending.previous, error.message
                ),
                NotificationType::Warning,
            ),
        }
    }
}

/// Aborts the watcher task when dropped, so a command future dropped mid-flight does not
/// leak it until the context signal fires.
struct AbortWatcher(Option<tokio::task::JoinHandle<()>>);

impl Drop for AbortWatcher {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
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
