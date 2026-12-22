//! Session catalog preparation and direct/Tier-B tool registration.
use maho_ext_api::ExtensionFailure;
use maho_ext_tool_search::service::ToolSearchService;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

use super::tier_b::{
    McpTierBRegistration, McpTierBRegistrationInput, McpTierBRegistry, register_mcp_tier_b_tools,
};
use crate::catalog::McpToolCatalogEntry;
use crate::config_schema::{Exposure, McpServerConfig, McpSettings, ResolvedMcpConfig};
use crate::connection::ServerConnectionState;
use crate::expose::policy::{McpExposurePolicyResult, compute_mcp_exposure_policy};
use crate::guard::output_guard::McpOutputArtifacts;
use crate::prompts::McpPromptServer;
use crate::resources::{McpResourceServer, create_mcp_resource_tools};
use crate::service_register::McpServiceRegistrationEntry;
use crate::tool_registrar::McpToolRegistrar;

#[derive(Default)]
pub struct McpSessionCatalog {
    pub registered_entries: Vec<McpToolCatalogEntry>,
    pub active_entries: Vec<McpToolCatalogEntry>,
    pub search_mode: bool,
    pub proxy_gateways: Vec<(String, Vec<McpToolCatalogEntry>)>,
    pub warnings: Vec<(String, String)>,
}

pub fn prepare_mcp_session_catalog(
    config: &ResolvedMcpConfig,
    catalogs: impl IntoIterator<Item = (String, Vec<McpToolCatalogEntry>)>,
    refresh_active_set_when_empty: bool,
) -> Option<McpSessionCatalog> {
    let mut prepared = McpSessionCatalog::default();
    for (name, catalog) in catalogs {
        let Some(server) = config
            .servers
            .get(&name)
            .and_then(|server| server.config.as_ref())
        else {
            continue;
        };
        let policy = compute_mcp_exposure_policy(&catalog, server, &config.settings);
        prepared.warnings.extend(
            policy
                .warnings
                .into_iter()
                .map(|warning| (name.clone(), warning)),
        );
        if policy.mode == Exposure::Search {
            prepared.search_mode = true;
        }
        if policy.mode == Exposure::Proxy {
            prepared
                .proxy_gateways
                .push((name, policy.filtered_entries));
        }
        prepared
            .registered_entries
            .extend(policy.registered_entries);
        prepared.active_entries.extend(policy.active_entries);
    }
    if prepared.registered_entries.is_empty()
        && prepared.active_entries.is_empty()
        && !prepared.search_mode
        && prepared.proxy_gateways.is_empty()
        && !refresh_active_set_when_empty
    {
        None
    } else {
        Some(prepared)
    }
}

pub struct McpSessionRegistration {
    pub registration: McpTierBRegistration,
    pub prompt_servers: Vec<McpPromptServer>,
    pub resource_servers: Vec<McpResourceServer>,
    pub registered_tools: Vec<String>,
    pub wiring_errors: Vec<String>,
    /// `mcpRegistrationIdentity` of each server's registered listing (session.ts `onRegistered`), keyed by
    /// server name: a connect-only refresh re-registers only a session whose identity went stale.
    pub registered_identities: std::collections::BTreeMap<String, String>,
    /// session.ts `config`: the configuration this registration was made under.
    pub config: ResolvedMcpConfig,
    /// session.ts `servers`: each server's catalog, connection generation and policy, keyed by server name.
    pub servers: std::collections::BTreeMap<String, McpServerRegistration>,
}

/// session.ts `ServerRegistration`: one server's registered catalog.
#[derive(Clone)]
pub struct McpServerRegistration {
    /// The connection the catalog came from (upstream keys the map by connection).
    pub connection: Arc<crate::connection::ServerConnection>,
    pub catalog: Option<crate::catalog_cache::McpCachedServerCatalog>,
    pub generation: u64,
    pub identity: String,
    /// The collected catalog was empty (no filter warning applies).
    pub catalog_empty: bool,
    pub policy: McpExposurePolicyResult<McpToolCatalogEntry>,
}

/// What a server change hands the next registration of the same session (session.ts `options.previous`).
#[derive(Clone)]
pub struct McpSessionReuse {
    pub config: ResolvedMcpConfig,
    pub servers: std::collections::BTreeMap<String, McpServerRegistration>,
    pub tier_b: super::tier_b::McpTierBPrevious,
}
impl McpSessionRegistration {
    /// The reusable parts of this registration for a server change of the same session.
    pub fn reuse(&self) -> McpSessionReuse {
        McpSessionReuse {
            config: self.config.clone(),
            servers: self.servers.clone(),
            tier_b: self
                .registration
                .previous(std::collections::BTreeSet::new()),
        }
    }
}

fn warn(entry: &McpServiceRegistrationEntry, message: &str) {
    let _ = entry
        .logger
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .log("warning", message, None, None);
}

fn request_timeout(server: &McpServerConfig) -> Duration {
    Duration::from_secs_f64(
        server
            .request_timeout_ms
            .unwrap_or(crate::config::MCP_DEFAULT_REQUEST_TIMEOUT_MS)
            / 1000.0,
    )
}

fn catalog_entry(
    entry: &McpServiceRegistrationEntry,
    _server: &McpServerConfig,
    settings: &McpSettings,
    tool: &Value,
    timeout: Duration,
    client: Option<Arc<crate::transport_sdk::McpClient>>,
) -> McpToolCatalogEntry {
    McpToolCatalogEntry {
        server: entry.name.clone(),
        tool: tool
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .into(),
        schema: tool.get("inputSchema").cloned().unwrap_or(Value::Null),
        output_schema: tool
            .get("outputSchema")
            .filter(|schema| schema.is_object() || schema.is_boolean())
            .cloned(),
        modern: entry
            .cached_catalog
            .as_ref()
            .is_some_and(|cached| cached.modern)
            || client
                .as_ref()
                .is_some_and(|client| crate::modern::request::is_modern_mcp_client(client)),
        description: tool
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_owned),
        annotations: tool.get("annotations").cloned(),
        request_timeout: timeout,
        client,
        runtime: None,
        connection: Some(entry.connection.clone()),
        ensure_connected: Some(entry.ensure_cached_tool_connected.clone()),
        ensure_fresh: Some(entry.ensure_fresh.clone()),
        agent_dir: entry.agent_dir.clone(),
        artifacts: entry.artifacts.clone(),
        output_guard: settings.output_guard.clone(),
        request_origin: entry.request_origin.clone(),
        invocation: entry.invocation.clone(),
    }
}

async fn build_catalog(
    entry: &McpServiceRegistrationEntry,
    server: &McpServerConfig,
    settings: &McpSettings,
) -> Vec<McpToolCatalogEntry> {
    let timeout = request_timeout(server);
    if let Some(cached) = &entry.cached_catalog {
        let client = entry.connection.client().ok();
        return cached
            .tools
            .iter()
            .map(|tool| catalog_entry(entry, server, settings, tool, timeout, client.clone()))
            .collect();
    }
    if entry.connection.state() == ServerConnectionState::Connected
        && let Ok(client) = entry.connection.client()
        && let Ok(collected) =
            crate::catalog::collect_tool_catalog(&entry.name, client, timeout).await
    {
        return collected
            .into_iter()
            .map(|mut collected| {
                collected.ensure_fresh = Some(entry.ensure_fresh.clone());
                collected.connection = Some(entry.connection.clone());
                collected.ensure_connected = Some(entry.ensure_cached_tool_connected.clone());
                collected.agent_dir = entry.agent_dir.clone();
                collected.artifacts = entry.artifacts.clone();
                collected.output_guard = settings.output_guard.clone();
                collected.request_origin = entry.request_origin.clone();
                collected.invocation = entry.invocation.clone();
                collected
            })
            .collect();
    }
    Vec::new()
}

fn resource_server(
    entry: &McpServiceRegistrationEntry,
    server: &McpServerConfig,
    settings: &McpSettings,
) -> Option<McpResourceServer> {
    let cached = entry.cached_catalog.as_ref()?;
    if cached.resources.is_empty() && cached.resource_templates.is_empty() {
        return None;
    }
    let client = entry.connection.client().ok()?;
    Some(McpResourceServer {
        server: entry.name.clone(),
        client,
        agent_dir: entry.agent_dir.clone().unwrap_or_default(),
        artifacts: entry
            .artifacts
            .clone()
            .unwrap_or_else(|| Arc::new(McpOutputArtifacts::default())),
        output_guard: settings.output_guard.clone(),
        request_timeout: request_timeout(server),
        resources: cached.resources.clone(),
        resource_templates: cached.resource_templates.clone(),
        connection: Some(entry.connection.clone()),
        request_origin: entry.request_origin.clone(),
        ensure_fresh: Some(entry.ensure_fresh.clone()),
    })
}

pub async fn register_direct_mcp_tools(
    registrar: Arc<dyn McpToolRegistrar>,
    config: &ResolvedMcpConfig,
    entries: Vec<McpServiceRegistrationEntry>,
    tool_search: Option<&mut ToolSearchService>,
    registry: &mut McpTierBRegistry,
    refresh_active_set_when_empty: bool,
) -> Result<Option<McpSessionRegistration>, ExtensionFailure> {
    let mut registered_entries: Vec<McpToolCatalogEntry> = Vec::new();
    let mut active_entries: Vec<McpToolCatalogEntry> = Vec::new();
    let mut search_mode = false;
    let mut proxy_gateways: Vec<(String, Vec<McpToolCatalogEntry>)> = Vec::new();
    let mut resource_servers: Vec<McpResourceServer> = Vec::new();
    let mut prompt_servers: Vec<McpPromptServer> = Vec::new();
    let mut wiring_errors: Vec<String> = Vec::new();
    let mut registered_identities = std::collections::BTreeMap::new();
    // session.ts: reuse the previous registration only under the same configuration.
    let previous = registry
        .previous
        .take()
        .filter(|previous| previous.config == *config);
    let mut servers = std::collections::BTreeMap::new();
    let mut reused_servers = std::collections::BTreeSet::new();
    for entry in &entries {
        let Some(server) = config
            .servers
            .get(&entry.name)
            .and_then(|server| server.config.as_ref())
        else {
            continue;
        };
        if entry.cached_catalog.is_none()
            && entry.connection.state() != ServerConnectionState::Connected
        {
            registered_identities.insert(
                entry.name.clone(),
                crate::catalog::mcp_registration_identity(&[], None),
            );
            continue;
        }
        // session.ts: a server whose cached catalog and connection generation are unchanged keeps its catalog,
        // identity and policy; only a changed server is collected again.
        let prior = previous
            .as_ref()
            .and_then(|previous| previous.servers.get(&entry.name))
            .filter(|prior| {
                Arc::ptr_eq(&prior.connection, &entry.connection)
                    && entry.cached_catalog.is_some()
                    && prior.catalog == entry.cached_catalog
                    && prior.generation == entry.connection.generation()
            })
            .cloned();
        let reused = prior.is_some();
        let registration = match prior {
            Some(prior) => prior,
            None => {
                let catalog = build_catalog(entry, server, &config.settings).await;
                McpServerRegistration {
                    connection: entry.connection.clone(),
                    catalog: entry.cached_catalog.clone(),
                    generation: entry.connection.generation(),
                    identity: crate::catalog::mcp_registration_identity(
                        &catalog,
                        entry.cached_catalog.as_ref(),
                    ),
                    catalog_empty: catalog.is_empty(),
                    policy: compute_mcp_exposure_policy(&catalog, server, &config.settings),
                }
            }
        };
        if reused {
            reused_servers.insert(entry.name.clone());
        }
        registered_identities.insert(entry.name.clone(), registration.identity.clone());
        servers.insert(entry.name.clone(), registration.clone());
        let policy = registration.policy;
        if policy.mode == Exposure::Search && tool_search.is_none() {
            wiring_errors.push(format!("MCP server {} resolved to search exposure but the shared tool_search service is unwired; its {} tool(s) were not registered. Host tool-search wiring must pass the service to register_mcp_lifecycle.", entry.name, policy.registered_entries.len()));
            continue;
        }
        if !reused && !registration.catalog_empty && policy.filtered_entries.is_empty() {
            for warning in &policy.warnings {
                warn(entry, warning);
            }
        }
        if let Some(cached) = &entry.cached_catalog
            && !cached.prompts.is_empty()
        {
            prompt_servers.push(McpPromptServer {
                server: entry.name.clone(),
                connection: entry.connection.clone(),
                request_timeout: request_timeout(server),
                prompts: cached.prompts.clone(),
                request_origin: entry.request_origin.clone(),
                ensure_fresh: Some(entry.ensure_fresh.clone()),
                bind_presentation: entry.bind_presentation.clone(),
            });
        }
        if let Some(resources) = resource_server(entry, server, &config.settings) {
            resource_servers.push(resources);
        }
        if policy.mode == Exposure::Search {
            search_mode = true;
        }
        if policy.mode == Exposure::Proxy {
            proxy_gateways.push((entry.name.clone(), policy.filtered_entries.clone()));
        }
        registered_entries.extend(policy.registered_entries);
        active_entries.extend(policy.active_entries);
    }
    if registered_entries.is_empty()
        && active_entries.is_empty()
        && !search_mode
        && proxy_gateways.is_empty()
        && wiring_errors.is_empty()
        && !refresh_active_set_when_empty
    {
        return Ok(None);
    }
    if registered_entries.is_empty()
        && active_entries.is_empty()
        && !search_mode
        && proxy_gateways.is_empty()
        && !refresh_active_set_when_empty
    {
        return Ok(Some(McpSessionRegistration {
            registration: McpTierBRegistration {
                searchable: Vec::new(),
                activate: {
                    let activate: maho_ext_tool_search::service::FeederActivate =
                        Arc::new(|_: &[String]| Ok(()));
                    activate
                },
                tools: Default::default(),
                gateways: Default::default(),
                stubbed: Default::default(),
            },
            prompt_servers,
            resource_servers,
            registered_tools: Vec::new(),
            wiring_errors,
            registered_identities,
            config: config.clone(),
            servers,
        }));
    }
    let utility_tools = if resource_servers.is_empty() {
        Vec::new()
    } else {
        let servers = resource_servers.clone();
        create_mcp_resource_tools(Arc::new(move || servers.clone()))
    };
    let agent_dir = entries
        .first()
        .and_then(|entry| entry.agent_dir.clone())
        .unwrap_or_default();
    let artifacts = entries
        .first()
        .and_then(|entry| entry.artifacts.clone())
        .unwrap_or_else(|| Arc::new(McpOutputArtifacts::default()));
    let registration = register_mcp_tier_b_tools(
        registrar,
        McpTierBRegistrationInput {
            registered_entries,
            active_entries,
            search_mode,
            proxy_gateways,
            utility_tools,
            settings: config.settings.clone(),
            agent_dir,
            artifacts,
            output_guard: config.settings.output_guard.clone(),
            previous: previous.map(|previous| super::tier_b::McpTierBPrevious {
                reused_servers,
                ..previous.tier_b
            }),
        },
        tool_search,
        registry,
        None,
    )?;
    let registered_tools = registration
        .searchable
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    Ok(Some(McpSessionRegistration {
        registration,
        prompt_servers,
        resource_servers,
        registered_tools,
        wiring_errors,
        registered_identities,
        config: config.clone(),
        servers,
    }))
}
