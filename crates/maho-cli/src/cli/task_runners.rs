//! Native executable/profile configuration shared by task launch and RPC respawn.

use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use senpi_task::runners::rpc::{
    model_admission::{RpcModelAdmissionOptions, create_rpc_model_admission},
    process::RpcSpawnDescriptor,
    spawn::{RpcSpawnRuntime, build_rpc_model_catalog_spawn, build_rpc_spawn_for_engine},
};
use senpi_task::runners::rpc_process::RpcProcessRunnerOptions;

pub struct NativeChildModelRegistry(pub maho_core::model_registry::ModelRegistry);

pub fn available_model_values(
    registry: &maho_core::model_registry::ModelRegistry,
) -> Vec<serde_json::Value> {
    registry
        .get_available()
        .into_iter()
        .filter_map(|model| serde_json::to_value(model).ok())
        .collect()
}

pub fn resolved_omo_config(
    cwd: &std::path::Path,
    env: &BTreeMap<String, String>,
) -> serde_json::Value {
    let config =
        maho_omo_config_resolution::load_senpi_omo_config(omo_config_core::LoadOmoConfigOptions {
            cwd: Some(cwd.to_string_lossy().into_owned()),
            env: Some(env.clone()),
            ..Default::default()
        })
        .config;
    maho_ai::model_execution_gate::apply_config(&config);
    config
}

/// The task planner's live omo config (`createLiveConfigProvider`): the register-time load, a
/// provider that re-reads per plan (250 ms cache), keeps the last good config when a reload
/// introduces an error and warns once per cause, and a dispatch-policy provider with no cache that
/// reads `task.allowedProviders` fresh at every child launch, both seeded from the same startup load.
pub fn live_omo_config(
    cwd: &std::path::Path,
    env: &BTreeMap<String, String>,
) -> (
    serde_json::Value,
    maho_omo_task::planner::ResolveOmoConfig,
    maho_omo_task::planner::ResolveOmoConfig,
) {
    use maho_omo_task::live_config_provider::{
        DEFAULT_LIVE_CONFIG_CACHE_TTL_MS, LiveConfigLoad, LiveConfigProviderOptions,
        create_live_config_provider, system_clock_ms,
    };
    let load: Arc<dyn Fn() -> LiveConfigLoad + Send + Sync> = {
        let cwd = cwd.to_path_buf();
        let env = env.clone();
        Arc::new(move || live_config_load(&cwd, &env))
    };
    let initial = load();
    let config = initial.config.clone();
    // The senpi-side selection paths (`/model`, the retry chain, the provider stream) never see the
    // omo config, so the config the planner adopts publishes its Fable execution gate setting
    // process-wide; a reload the provider rejects leaves the last good config's setting in force.
    maho_ai::model_execution_gate::apply_config(&config);
    let provider_with_ttl = |cache_ttl_ms: u64, initial: LiveConfigLoad| {
        let load = load.clone();
        let provider = create_live_config_provider(LiveConfigProviderOptions {
            load_config: Arc::new(move || Ok(load())),
            initial,
            merged_config_path: omo_config_core::MERGED_OMO_CONFIG_PATH.to_string(),
            warn: Arc::new(|message: &str, meta: serde_json::Value| {
                maho_ext_api::diagnostic(&format!("{message}: {meta}"));
            }),
            cache_ttl_ms,
            now: Arc::new(system_clock_ms),
        });
        let provider: maho_omo_task::planner::ResolveOmoConfig = Arc::new(move || {
            let adopted = provider();
            maho_ai::model_execution_gate::apply_config(&adopted);
            adopted
        });
        provider
    };
    let planner = provider_with_ttl(DEFAULT_LIVE_CONFIG_CACHE_TTL_MS, initial.clone());
    let dispatch_policy = provider_with_ttl(0, initial);
    (config, planner, dispatch_policy)
}

fn live_config_load(
    cwd: &std::path::Path,
    env: &BTreeMap<String, String>,
) -> maho_omo_task::live_config_provider::LiveConfigLoad {
    use maho_omo_config_resolution::SenpiConfigDiagnostic;
    use maho_omo_task::live_config_provider::{LiveConfigDiagnostic, LiveConfigLoad};
    let loaded =
        maho_omo_config_resolution::load_senpi_omo_config(omo_config_core::LoadOmoConfigOptions {
            cwd: Some(cwd.to_string_lossy().into_owned()),
            env: Some(env.clone()),
            ..Default::default()
        });
    let diagnostics = loaded
        .diagnostics
        .iter()
        .map(|diagnostic| match diagnostic {
            SenpiConfigDiagnostic::Config(diagnostic) => LiveConfigDiagnostic {
                kind: diagnostic.kind.to_string(),
                path: diagnostic.path.clone(),
                message: diagnostic.message.clone(),
            },
            SenpiConfigDiagnostic::Model(diagnostic) => LiveConfigDiagnostic {
                kind: diagnostic.kind.to_string(),
                path: diagnostic.path.clone(),
                message: diagnostic.message.clone(),
            },
        })
        .collect();
    LiveConfigLoad {
        config: loaded.config,
        diagnostics,
        source_paths: loaded
            .loaded
            .sources
            .iter()
            .map(|source| source.path.clone())
            .collect(),
    }
}

/// `registerModelRoutingRpc` inputs (omo #14025): the register-time cwd, a merged-config read per
/// answer, the session registry and the planner's own agent table.
pub fn model_routing_rpc_deps(
    cwd: PathBuf,
    env: BTreeMap<String, String>,
    registry: Arc<dyn senpi_task::host::SenpiModelRegistry>,
    engine: &maho_omo_task::engine::TaskEngine,
) -> maho_omo_task::model_routing_rpc::ModelRoutingRpcDeps {
    const UNREADABLE_CONFIG_KINDS: [&str; 3] = ["read", "parse", "validation"];
    let agents: Vec<(String, senpi_task::agents::AgentDefinition)> = engine
        .agents
        .iter()
        .map(|(name, agent)| (name.clone(), agent.clone()))
        .collect();
    maho_omo_task::model_routing_rpc::ModelRoutingRpcDeps {
        cwd: Arc::new(move || cwd.clone()),
        load_config: Arc::new(move |project_dir: &std::path::Path| {
            let loaded = maho_omo_config_resolution::load_senpi_omo_config(
                omo_config_core::LoadOmoConfigOptions {
                    cwd: Some(project_dir.to_string_lossy().into_owned()),
                    env: Some(env.clone()),
                    ..Default::default()
                },
            );
            let unreadable = loaded
                .diagnostics
                .iter()
                .filter_map(|diagnostic| match diagnostic {
                    maho_omo_config_resolution::SenpiConfigDiagnostic::Config(diagnostic)
                        if UNREADABLE_CONFIG_KINDS.contains(&diagnostic.kind) =>
                    {
                        Some(diagnostic.message.clone())
                    }
                    maho_omo_config_resolution::SenpiConfigDiagnostic::Model(diagnostic)
                        if UNREADABLE_CONFIG_KINDS.contains(&diagnostic.kind) =>
                    {
                        Some(diagnostic.message.clone())
                    }
                    _ => None,
                })
                .collect();
            maho_omo_task::model_routing_rpc::ModelRoutingConfig {
                config: loaded.config,
                unreadable,
            }
        }),
        registry: Arc::new(move || Some(registry.clone())),
        planner: Arc::new(
            move || maho_omo_task::model_routing_rows::ModelRoutingPlannerInputs {
                agents: agents.clone(),
                parent_service_tier: None,
            },
        ),
    }
}

impl senpi_task::manager::parent_registry_context::ChildModelRegistry for NativeChildModelRegistry {
    fn find(
        &self,
        provider: &str,
        model_id: &str,
    ) -> Option<senpi_task::runners::in_process::child_options::HostHandle> {
        self.0.find(provider, model_id).map(|model| {
            Arc::new(model) as senpi_task::runners::in_process::child_options::HostHandle
        })
    }

    fn auth_storage(&self) -> senpi_task::runners::in_process::child_options::HostHandle {
        self.0.auth_storage.clone()
    }

    fn model_runtime(&self) -> Option<senpi_task::runners::in_process::child_options::HostHandle> {
        Some(Arc::new(self.0.model_runtime.clone()))
    }

    fn available_models(&self) -> Vec<serde_json::Value> {
        available_model_values(&self.0)
    }
}

pub fn live_parent_registry(
    parent: Arc<dyn Fn() -> Option<maho_core::agent_session::AgentSession> + Send + Sync>,
) -> senpi_task::manager::parent_registry_context::ParentModelRegistryResolver {
    Arc::new(move || {
        parent().map(|session| {
            Arc::new(NativeChildModelRegistry(session.model_registry().clone()))
                as Arc<dyn senpi_task::manager::parent_registry_context::ChildModelRegistry>
        })
    })
}

pub fn native_child_session_manager(
    child: &senpi_task::runners::in_process::child_options::ChildSessionOptions,
) -> Result<maho_core::session_manager::SessionManager, senpi_task::host::HostError> {
    // An ephemeral child keeps no transcript (senpi#8850): it runs on an in-memory session.
    if !child.session_manager.is_persisted() {
        return Ok(maho_core::session_manager::SessionManager::in_memory(
            &child.cwd, None, None,
        ));
    }
    super::default_extensions::register_history_load_folds();
    maho_core::session_manager::SessionManager::open(
        &child.session_manager.session_file().to_string_lossy(),
        Some(child.session_manager.session_dir()),
        Some(&child.cwd),
        None,
    )
    .map_err(|message| senpi_task::host::HostError { message })
}

pub(crate) fn workpool_yield_tool(
    identity: &senpi_task::runners::in_process::child_options::WorkpoolChildIdentity,
    cwd: &str,
) -> maho_ext_api::ToolDefinition {
    workpool_yield_tool_with_events(identity, cwd, None)
}

pub type WorkpoolEvents = Arc<dyn Fn(senpi_task::workpool::types::WorkpoolEvent) + Send + Sync>;

pub(crate) fn workpool_yield_tool_with_events(
    identity: &senpi_task::runners::in_process::child_options::WorkpoolChildIdentity,
    cwd: &str,
    emit: Option<WorkpoolEvents>,
) -> maho_ext_api::ToolDefinition {
    let store = senpi_task::workpool::store::WorkpoolStore::new(&identity.state_dir);
    let tasks = senpi_task::store::TaskRecordStore::new(&senpi_task::store::StateDirConfig {
        project_dir: cwd.into(),
        task_state_dir: Some(identity.state_dir.clone().into()),
    });
    let yield_result = Arc::new(
        senpi_task::workpool::worker_capability::create_workpool_yield_capability(
            store,
            tasks,
            identity.task_id.clone(),
            identity.run_epoch,
            emit.map(|emit| {
                Box::new(move |event| emit(event))
                    as senpi_task::workpool::worker_capability::WorkpoolEventSink
            }),
        ),
    );
    maho_ext_api::ToolDefinition::new(
        "workpool",
        "Yield keyed results for this worker's current assignment.",
        serde_json::json!({"type":"object","additionalProperties":false,"required":["op","results"],"properties":{"op":{"const":"yield"},"results":{"type":"array","items":{}}}}),
        Arc::new(move |call| {
            let yield_result = yield_result.clone();
            Box::pin(async move {
                let (pool_id, generation, receipts) = yield_result(call.params)
                    .map_err(|error| maho_tools::ToolError::Message(error.to_string()))?;
                let results = receipts.into_iter().map(|receipt| match receipt {
                        senpi_task::workpool::worker_capability::WorkpoolYieldReceipt::Accepted { key, item_id } => serde_json::json!({"key":key,"item_id":item_id,"accepted":true}),
                        senpi_task::workpool::worker_capability::WorkpoolYieldReceipt::Duplicate { key, item_id } => serde_json::json!({"key":key,"item_id":item_id,"accepted":true,"duplicate":true}),
                        senpi_task::workpool::worker_capability::WorkpoolYieldReceipt::Refused(error) => serde_json::json!({"accepted":false,"code":error.code,"message":error.message,"key":error.key}),
                    }).collect::<Vec<_>>();
                let result = serde_json::json!({"pool_id":pool_id,"generation":generation,"results":results});
                Ok(maho_ext_api::ToolResult {
                    content: vec![maho_ext_api::ToolContent::text(result.to_string())],
                    details: Some(result),
                    structured_content: None,
                    is_error: None,
                })
            })
        }),
    )
}

struct NativeParentTool {
    name: String,
    description: String,
    parent: Arc<dyn Fn() -> Option<maho_core::agent_session::AgentSession> + Send + Sync>,
    executor: tokio::runtime::Handle,
}

pub fn native_child_sdk_options(
    child: &senpi_task::runners::in_process::child_options::ChildSessionOptions,
    mut custom_tools: Vec<maho_ext_api::ToolDefinition>,
) -> Result<maho_core::sdk::CreateAgentSessionOptions, senpi_task::host::HostError> {
    let failure = |message: String| senpi_task::host::HostError { message };
    if custom_tools.len() != child.custom_tools.len()
        || custom_tools
            .iter()
            .zip(&child.custom_tools)
            .any(|(native, child)| native.name != child.name())
    {
        return Err(failure(
            "Native child definitions must preserve the imported custom tool inventory and order"
                .into(),
        ));
    }
    if let Some(identity) = &child.workpool_identity {
        custom_tools.push(workpool_yield_tool(identity, &child.cwd));
    }
    let auth_storage = child
        .auth_storage
        .clone()
        .map(|handle| {
            handle
                .downcast::<maho_core::auth_storage::AuthStorage>()
                .map_err(|_| failure("Child auth storage is not native AuthStorage".into()))
        })
        .transpose()?;
    let model_runtime = child
        .model_runtime
        .as_ref()
        .map(|handle| {
            handle
                .downcast_ref::<maho_core::model_runtime::ModelRuntime>()
                .cloned()
                .ok_or_else(|| failure("Child model runtime is not native ModelRuntime".into()))
        })
        .transpose()?;
    let model_registry = child
        .model_registry
        .as_ref()
        .map(|handle| {
            handle
                .downcast_ref::<NativeChildModelRegistry>()
                .map(|registry| registry.0.clone())
                .ok_or_else(|| {
                    failure("Child model registry is not the native parent facade".into())
                })
        })
        .transpose()?;
    let model = child
        .model
        .as_ref()
        .map(|handle| {
            handle
                .downcast_ref::<maho_ai::types::Model>()
                .cloned()
                .ok_or_else(|| failure("Child model is not native Model".into()))
        })
        .transpose()?;
    let thinking_selection = child
        .thinking_level
        .as_deref()
        .map(|level| {
            maho_ai::types::ModelThinkingLevel::parse(level)
                .map(|level| maho_ai::types::ThinkingSelection {
                    level,
                    source: maho_ai::types::ThinkingSelectionSource::Explicit,
                    legacy_variant_id: None,
                })
                .ok_or_else(|| failure(format!("Invalid child thinking level: {level}")))
        })
        .transpose()?;
    let minimal_resources = match child.resource_loader {
        senpi_task::runners::in_process::child_options::ChildResourceLoader::Minimal => true,
    };
    let mut scoped_models = Vec::new();
    if let Some(models) = &child.scoped_models {
        // An empty scope means every model to the session, so a set but empty scope never starts one.
        if models.is_empty() {
            return Err(failure("Child scoped models are empty".to_string()));
        }
        for entry in models {
            let model = serde_json::from_value::<maho_ai::types::Model>(entry.model.clone())
                .map_err(|error| failure(format!("Invalid child scoped model: {error}")))?;
            scoped_models.push(maho_core::agent_session::SessionModelEntry {
                model,
                thinking_level: None,
                thinking_selection: None,
                service_tier: None,
            });
        }
    }
    Ok(maho_core::sdk::CreateAgentSessionOptions {
        cwd: Some(child.cwd.clone()),
        agent_dir: child.agent_dir.clone(),
        auth_storage,
        model_runtime,
        model_registry,
        model,
        thinking_selection,
        scoped_models,
        custom_tools,
        minimal_resources,
        session_manager: Some(native_child_session_manager(child)?),
        settings_manager: Some(native_child_settings(&child.settings)),
        tools: child.tools.clone(),
        exclude_tools: child.exclude_tools.clone(),
        system_prompt: child.system_prompt.clone(),
        ..Default::default()
    })
}

pub fn native_child_settings(
    retry: &senpi_task::runners::in_process::runtime_fallback_settings::RetryFallbackSettings,
) -> maho_core::settings_manager::SettingsManager {
    native_child_settings_with_project_trust(retry, false)
}

pub fn native_child_settings_with_project_trust(
    retry: &senpi_task::runners::in_process::runtime_fallback_settings::RetryFallbackSettings,
    project_trusted: bool,
) -> maho_core::settings_manager::SettingsManager {
    let mut settings = maho_core::settings_manager::SettingsManager::from_storage(
        Box::<maho_core::settings_manager::InMemorySettingsStorage>::default(),
        project_trusted,
    );
    settings.apply_overrides(&child_retry_overrides(retry));
    settings
}

/// `createRuntimeFallbackSettings`: a task child's settings are a private in-memory copy of its caller's
/// global and project settings, with only the fallback policy replaced by the child's own. Its builtin
/// extensions read them; nothing the child writes reaches the caller's files.
pub fn task_child_settings(
    retry: &senpi_task::runners::in_process::runtime_fallback_settings::RetryFallbackSettings,
    caller: Option<&maho_core::agent_session::AgentSession>,
    child_cwd: &str,
) -> maho_core::settings_manager::SettingsManager {
    use maho_core::settings_manager::{
        InMemorySettingsStorage, SettingsManager, SettingsScope, SettingsStorage,
    };
    let storage = InMemorySettingsStorage::default();
    let project_trusted = child_project_trusted(caller, child_cwd);
    if let Some(caller) = caller {
        let (global, project) = caller.with_settings_manager(|manager| {
            (
                without_child_owned_retry(manager.get_global(), retry),
                without_child_owned_retry(manager.get_project(), retry),
            )
        });
        for (scope, settings) in [
            (SettingsScope::Global, global),
            (SettingsScope::Project, project),
        ] {
            let content = serde_json::Value::Object(settings).to_string();
            if let Err(error) = storage.with_lock(scope, &mut |_| Some(content.clone())) {
                maho_ext_api::diagnostic(&format!("Task child settings copy failed: {error}"));
            }
        }
    }
    let mut settings = SettingsManager::from_storage(Box::new(storage), project_trusted);
    settings.apply_overrides(&child_retry_overrides(retry));
    // From its first run on the child is "rpc", where a run that ends with its context half full also prepares a
    // summary: one more paid request, which a finished child does not need (omo#17785).
    settings.apply_overrides(&serde_json::Map::from_iter([(
        "compaction".to_owned(),
        serde_json::json!({"idleCompactionEnabled": false}),
    )]));
    settings
}

/// The parent's project-trust decision for a child's folder. A yes was given for the parent's folder and goes
/// along to the same real folder only; for any other one, the decision saved for that folder counts
/// (omo 7269147a51).
fn child_project_trusted(
    caller: Option<&maho_core::agent_session::AgentSession>,
    child_cwd: &str,
) -> bool {
    let Some(caller) = caller else {
        return false;
    };
    if !caller.with_settings_manager(|manager| manager.is_project_trusted()) {
        return false;
    }
    if is_same_folder(&caller.cwd(), child_cwd) {
        return true;
    }
    let agent_dir = caller.agent_dir();
    match maho_core::trust_manager::ProjectTrustStore::new(&agent_dir).get(child_cwd) {
        Ok(decision) => decision == Some(true),
        Err(error) => {
            maho_ext_api::diagnostic(&format!(
                "senpi-task could not read the saved project trust; the child's folder is not trusted: {error}"
            ));
            false
        }
    }
}

/// `realpathSync.native(left) === realpathSync.native(right)`: a folder that is gone or unreadable is nobody's.
fn is_same_folder(left: &str, right: &str) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// `withoutChildOwnedRetry`: a project layer merges over global, so a key the child owns that stayed in either
/// layer could beat the child's value.
fn without_child_owned_retry(
    settings: &maho_core::settings_manager::Settings,
    retry: &senpi_task::runners::in_process::runtime_fallback_settings::RetryFallbackSettings,
) -> maho_core::settings_manager::Settings {
    let mut settings = settings.clone();
    if let Some(block) = settings
        .get_mut("retry")
        .and_then(serde_json::Value::as_object_mut)
    {
        for key in [
            "modelFallback",
            "fallbackChains",
            "fallbackRevertPolicy",
            "modelConfigFallback",
        ] {
            block.remove(key);
        }
        if retry.max_retries.is_some() {
            block.remove("maxRetries");
        }
        if retry.base_delay_ms.is_some() {
            block.remove("baseDelayMs");
        }
    }
    settings
}

fn child_retry_overrides(
    retry: &senpi_task::runners::in_process::runtime_fallback_settings::RetryFallbackSettings,
) -> maho_core::settings_manager::Settings {
    let mut retry_block = serde_json::Map::new();
    retry_block.insert(
        "modelFallback".into(),
        serde_json::Value::Bool(retry.model_fallback),
    );
    retry_block.insert("fallbackChains".into(), serde_json::json!(retry.chains));
    // A chained child hops past a `400 unknown provider` to its next designated model (#10832).
    if retry.model_config_fallback {
        retry_block.insert("modelConfigFallback".into(), serde_json::Value::Bool(true));
    }
    // `maxRetries` and `baseDelayMs` are INDEPENDENT optionals: each is written only when the child
    // set it, and `Some(0)` is preserved (0 is a real budget, not "absent").
    if let Some(max_retries) = retry.max_retries {
        retry_block.insert("maxRetries".into(), serde_json::Value::from(max_retries));
    }
    if let Some(base_delay_ms) = retry.base_delay_ms {
        retry_block.insert("baseDelayMs".into(), serde_json::Value::from(base_delay_ms));
    }
    serde_json::Map::from_iter([("retry".into(), serde_json::Value::Object(retry_block))])
}

/// The permission flags a task child starts with: the parent's `--permission` rules and its preset. An explicit
/// `--permission-preset` goes on as given, the default preset included: the child reads the settings files too, and
/// without the flag a settings preset would replace the parent's choice. Without one, the settings preset goes on
/// when it is not the default.
pub fn inherited_permission_flags(
    parent: &maho_core::agent_session::AgentSession,
) -> Vec<(&'static str, maho_ext_api::FlagValue)> {
    let mut flags = Vec::new();
    if let Some(rules) = parent.flag_value("permission") {
        flags.push(("permission", rules));
    }
    let cli = match parent.flag_value("permission-preset") {
        Some(maho_ext_api::FlagValue::String(value)) => {
            maho_ext_permission_system::cli::parse_permission_preset_flag(&value)
        }
        _ => None,
    };
    let preset = cli.or_else(|| {
        parent.with_settings_manager(|manager| {
            maho_ext_permission_system::settings::explicit_non_default_preset(
                manager,
                None,
                manager.is_project_trusted(),
            )
        })
    });
    if let Some(name) = preset
        .and_then(|preset| serde_json::to_value(preset).ok())
        .and_then(|value| value.as_str().map(str::to_owned))
    {
        flags.push(("permission-preset", maho_ext_api::FlagValue::String(name)));
    }
    flags
}

pub fn native_shared_parent_tool_definition(
    name: &str,
    parent: Arc<dyn Fn() -> Option<maho_core::agent_session::AgentSession> + Send + Sync>,
) -> Result<maho_ext_api::ToolDefinition, senpi_task::host::HostError> {
    let session = parent().ok_or_else(|| senpi_task::host::HostError {
        message: "Parent session retired".into(),
    })?;
    let mut definition =
        session
            .get_tool_definition(name)
            .ok_or_else(|| senpi_task::host::HostError {
                message: format!("Shared parent tool {name} has no native definition"),
            })?;
    session
        .get_registered_tool(name)
        .ok_or_else(|| senpi_task::host::HostError {
            message: format!("Shared parent tool {name} is not executable"),
        })?;
    let name = name.to_owned();
    definition.execute = Arc::new(move |call| {
        let parent = parent.clone();
        let name = name.clone();
        Box::pin(async move {
            call.signal.check()?;
            let parent = parent()
                .ok_or_else(|| maho_tools::ToolError::Message("Parent session retired".into()))?;
            let controller = maho_ai::utils::abort::AbortController::new();
            let updates = call.on_update.map(|update| {
                Arc::new(move |result| {
                    let result = serde_json::to_value(result)
                        .and_then(serde_json::from_value)
                        .map_err(maho_tools::ToolError::from)
                        .and_then(|result| update(result));
                    if let Err(error) = result {
                        eprintln!("Tool update failed: {error}");
                    }
                }) as maho_agent::AgentToolUpdateCallback
            });
            let operation = parent.execute_prepared_shared_tool(
                call.id,
                &name,
                call.params,
                maho_core::agent_session::ExecuteToolOptions {
                    signal: Some(controller.signal()),
                    activate_inactive_tool: None,
                },
                updates,
            );
            let result = tokio::select! {
                biased;
                () = call.signal.cancelled() => {
                    controller.abort(None);
                    return Err(maho_tools::ToolError::Aborted);
                }
                result = operation => result,
            }
            .map_err(|error| maho_tools::ToolError::Message(error.to_string()))?;
            serde_json::to_value(result)
                .and_then(serde_json::from_value)
                .map_err(maho_tools::ToolError::from)
        })
    });
    Ok(definition)
}

impl senpi_task::runners::in_process::shared_tool_filter::ChildTool for NativeParentTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }

    fn execute(
        &self,
        tool_call_id: &str,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, senpi_task::host::HostError> {
        let failure = |message: String| senpi_task::host::HostError { message };
        let parent = (self.parent)().ok_or_else(|| failure("Parent session retired".into()))?;
        let executor = self.executor.clone();
        let name = self.name.clone();
        let tool_call_id = tool_call_id.to_owned();
        let input = input.clone();
        let execute =
            move || run_native_parent_tool(&executor, &parent, &tool_call_id, &name, input, None);
        if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::Builder::new()
                .name("native-parent-tool".into())
                .spawn(execute)
                .map_err(|error| failure(error.to_string()))?
                .join()
                .map_err(|_| failure("Native parent tool worker panicked".into()))?
        } else {
            execute()
        }
    }

    /// Runs the blocking parent execution on tokio's blocking pool so the async caller's worker
    /// thread is not parked on a dedicated OS thread's `join()`.
    fn execute_async<'a>(
        &'a self,
        tool_call_id: &'a str,
        input: &'a serde_json::Value,
        signal: Option<maho_ai::utils::abort::AbortSignal>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<serde_json::Value, senpi_task::host::HostError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let failure = |message: String| senpi_task::host::HostError { message };
            if let Some(signal) = &signal {
                signal
                    .throw_if_aborted()
                    .map_err(|error| failure(error.to_string()))?;
            }
            if tokio::runtime::Handle::try_current().is_err() {
                return self.execute(tool_call_id, input);
            }
            let parent = (self.parent)().ok_or_else(|| failure("Parent session retired".into()))?;
            let executor = self.executor.clone();
            let name = self.name.clone();
            let tool_call_id = tool_call_id.to_owned();
            let input = input.clone();
            tokio::task::spawn_blocking(move || {
                run_native_parent_tool(&executor, &parent, &tool_call_id, &name, input, signal)
            })
            .await
            .map_err(|_| failure("Native parent tool worker panicked".into()))?
        })
    }
}

fn run_native_parent_tool(
    executor: &tokio::runtime::Handle,
    parent: &maho_core::agent_session::AgentSession,
    tool_call_id: &str,
    name: &str,
    input: serde_json::Value,
    signal: Option<maho_ai::utils::abort::AbortSignal>,
) -> Result<serde_json::Value, senpi_task::host::HostError> {
    let failure = |message: String| senpi_task::host::HostError { message };
    let result = executor
        .block_on(parent.execute_tool_with_call_id(
            tool_call_id,
            name,
            input,
            maho_core::agent_session::ExecuteToolOptions {
                signal,
                activate_inactive_tool: None,
            },
        ))
        .map_err(|error| failure(error.to_string()))?;
    if result.is_error == Some(true) {
        let message = result
            .content
            .iter()
            .filter_map(|part| match part {
                maho_ai::types::ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        return Err(failure(message));
    }
    serde_json::to_value(result).map_err(|error| failure(error.to_string()))
}

pub fn live_parent_tools(
    parent: Arc<dyn Fn() -> Option<maho_core::agent_session::AgentSession> + Send + Sync>,
    executor: tokio::runtime::Handle,
) -> Arc<
    dyn Fn() -> Vec<senpi_task::runners::in_process::shared_tool_filter::ChildToolRef>
        + Send
        + Sync,
> {
    // Every in-process child keeps its tool list for as long as it stays resident (it can be
    // reopened), so a per-child deep copy of every parent tool description grows memory with each
    // completed child. Children share one `Arc` per unchanged parent tool instead.
    type ToolCache = std::collections::HashMap<
        String,
        (
            String,
            senpi_task::runners::in_process::shared_tool_filter::ChildToolRef,
        ),
    >;
    let cache: Arc<std::sync::Mutex<ToolCache>> = Arc::default();
    Arc::new(move || match parent() {
        Some(session) => {
            let mut cache = cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let tools: Vec<_> = session
                .get_all_tools()
                .into_iter()
                .filter_map(|tool| {
                    session.get_registered_tool(&tool.name)?;
                    if let Some((description, shared)) = cache.get(&tool.name)
                        && *description == tool.description
                    {
                        return Some(Arc::clone(shared));
                    }
                    let shared = Arc::new(NativeParentTool {
                        name: tool.name.clone(),
                        description: tool.description.clone(),
                        parent: parent.clone(),
                        executor: executor.clone(),
                    })
                        as senpi_task::runners::in_process::shared_tool_filter::ChildToolRef;
                    cache.insert(tool.name, (tool.description, Arc::clone(&shared)));
                    Some(shared)
                })
                .collect();
            cache.retain(|name, _| tools.iter().any(|tool| tool.name() == name));
            tools
        }
        None => Vec::new(),
    })
}

/// Both builders use the same native binary, agent home, environment and extensions.
/// Admission retains the bounded catalog probe rather than admitting unconditionally.
pub fn native_rpc_options(
    executable: PathBuf,
    agent_dir: &str,
    mut parent_env: BTreeMap<String, String>,
    inherited_extensions: Vec<String>,
) -> RpcProcessRunnerOptions {
    parent_env.insert("MAHO_CODING_AGENT_DIR".into(), agent_dir.into());
    // Upstream extensions write process.env (Orca deletes the consumed prefill and publishes the
    // status owner pid), so later children inherit those writes.
    maho_ext_api::process_env::apply(&mut parent_env);
    let native_compatibility = std::env::current_exe()
        .ok()
        .and_then(|path| std::fs::canonicalize(path).ok())
        .zip(std::fs::canonicalize(&executable).ok())
        .is_some_and(|(running, target)| running == target)
        .then_some(senpi_task::runners::engine_spawned_by::PROVIDER_REFUSAL_MIN_ENGINE_VERSION);
    let executable = executable.to_string_lossy().into_owned();
    let native = executable.clone();
    let runtime = RpcSpawnRuntime {
        is_bun_binary: false,
        exec_path: executable,
        platform: match std::env::consts::OS {
            "macos" => "darwin",
            "windows" => "win32",
            platform => platform,
        }
        .into(),
        parent_env,
        resolve_rpc_entry: Arc::new(String::new),
        resolve_senpi_executable: Some(Arc::new(move |_| Some(native.clone()))),
        on_warning: None,
    };
    let catalog = runtime.clone();
    RpcProcessRunnerOptions {
        build_spawn: Some(Arc::new(move |spec| {
            // Only the running executable inherits the native implementation's compatibility;
            // another target must prove support using its own manifest.
            native_profile(build_rpc_spawn_for_engine(
                spec,
                &runtime,
                native_compatibility,
            ))
        })),
        model_admission: Some(create_rpc_model_admission(RpcModelAdmissionOptions {
            build_spawn: Some(Arc::new(move |spec| {
                native_profile(build_rpc_model_catalog_spawn(spec, &catalog))
            })),
            ..Default::default()
        })),
        inherited_extensions,
        ..Default::default()
    }
}

/// Children inherit the parent's effective permission preset only when it is explicitly non-default; a
/// default parent leaves its children on the default preset.
pub fn with_inherited_permission_preset(
    mut options: RpcProcessRunnerOptions,
    preset: Option<String>,
) -> RpcProcessRunnerOptions {
    // Take the native builder only when a preset wraps it: a dropped builder sends children to
    // whichever `senpi` is on PATH instead of this binary.
    if let Some(preset) = preset
        && let Some(build) = options.build_spawn.take()
    {
        options.build_spawn = Some(Arc::new(move |spec| {
            let mut spec = spec.clone();
            spec.permission_preset.get_or_insert_with(|| preset.clone());
            build(&spec)
        }));
    }
    options
}

pub fn authenticated_rpc_options(
    mut options: RpcProcessRunnerOptions,
    parent: Arc<dyn Fn() -> Option<maho_core::agent_session::AgentSession> + Send + Sync>,
) -> RpcProcessRunnerOptions {
    let catalog_admission = options.model_admission.take();
    options.model_admission = Some(Arc::new(move |spec| {
        let unavailable = |message| {
            senpi_task::runners::RunnerFailure::new(
                senpi_task::runners::RunnerFailureKind::ModelUnavailable,
                message,
            )
        };
        let session = parent().ok_or_else(|| unavailable("Parent session retired".to_owned()))?;
        let reference = match spec
            .model
            .as_deref()
            .filter(|model| !model.trim().is_empty())
        {
            Some(reference) => reference,
            None => {
                return Err(unavailable(
                    "Authenticated process admission requires the planner's resolved model"
                        .to_owned(),
                ));
            }
        };
        let model = senpi_task::manager::parent_registry_context::find_model_reference(
            |provider, id| session.model_registry().find(provider, id),
            reference,
        )
        .ok_or_else(|| {
            unavailable(format!(
                "Task model {reference} is not registered in the live parent"
            ))
        })?;
        if !session.model_registry().has_configured_auth(&model) {
            return Err(unavailable(format!(
                "Task model {reference} has no configured parent authentication"
            )));
        }
        match &catalog_admission {
            Some(admit) => admit(spec),
            None => Err(unavailable(
                "Native child catalog admission is not configured".to_owned(),
            )),
        }
    }));
    options
}

fn native_profile(mut descriptor: RpcSpawnDescriptor) -> RpcSpawnDescriptor {
    // The imported builder owns member-environment filtering and isolated session paths.
    // The native host reads the MAHO spelling of that same path.
    if let Some(path) = descriptor
        .env
        .get("SENPI_CODING_AGENT_SESSION_DIR")
        .cloned()
    {
        descriptor
            .env
            .insert("MAHO_CODING_AGENT_SESSION_DIR".into(), path);
    }
    descriptor
}
