//! Tier-B adaptive exposure wiring: search-mode registration, stub swap,
//! promotion, and the shared-catalog feed used by `exposure:"auto"`.
use maho_ext_api::{ExtensionFailure, ToolDefinition, ToolExecutionMode, ToolResult};
use maho_ext_tool_search::engine::document::{ToolSearchDocument, ToolSearchSource};
use maho_ext_tool_search::engine::marker::derive_mcp_registration_id;
use maho_ext_tool_search::service::{FeederActivate, ToolSearchService};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use super::proxy::{create_mcp_proxy_tool, mcp_proxy_renderers};
use super::register::{
    McpGuardDefaults, create_mcp_tool_definition, map_mcp_catalog_names, mcp_tool_renderers,
};
use crate::active_set::register_rendered_tools_preserving_active_set_with;
use crate::catalog::McpToolCatalogEntry;
use crate::config_schema::{McpSettings, OutputGuardSettings};
use crate::guard::output_guard::McpOutputArtifacts;
use crate::tool_registrar::McpToolRegistrar;

fn poisoned<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn order_active_set(
    names: &[String],
    reference: &[String],
    catalog_names: &BTreeSet<String>,
) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let unique = names
        .iter()
        .filter(|name| seen.insert((*name).clone()))
        .cloned()
        .collect::<Vec<_>>();
    let rank = reference
        .iter()
        .enumerate()
        .map(|(index, name)| (name, index))
        .collect::<BTreeMap<_, _>>();
    let mut base = unique
        .iter()
        .filter(|name| !catalog_names.contains(*name))
        .cloned()
        .collect::<Vec<_>>();
    base.sort_by_key(|name| rank.get(name).copied().unwrap_or(usize::MAX));
    let mut catalog = unique
        .into_iter()
        .filter(|name| catalog_names.contains(name))
        .collect::<Vec<_>>();
    catalog.sort_by_cached_key(|name| name.encode_utf16().collect::<Vec<_>>());
    base.extend(catalog);
    base
}

pub struct McpStubPromotion {
    pub full: ToolDefinition,
    pub promote: Arc<dyn Fn() -> Result<(), ExtensionFailure> + Send + Sync>,
}

pub fn build_mcp_stub_definition(
    name: &str,
    promotion: Option<McpStubPromotion>,
) -> ToolDefinition {
    let description = if promotion.is_some() {
        format!(
            "Deferred MCP tool. Call {name} with its real arguments; it activates and runs on this first call (tool_search lists its schema)."
        )
    } else {
        format!(
            "Inactive MCP tool. Run tool_search to activate {name}, then call it on your next turn."
        )
    };
    let name_owned = name.to_owned();
    // tier-b.ts: the stub dispatches the promoted definition's operation for the same input.
    let forwarded = promotion.as_ref().map(|promotion| promotion.full.clone());
    let promotion = promotion.map(Arc::new);
    let mut definition = ToolDefinition::new(
        name,
        &description,
        json!({"type":"object","properties":{},"additionalProperties":true}),
        Arc::new(move |call| {
            let promotion = promotion.clone();
            let name = name_owned.clone();
            Box::pin(async move {
                match promotion {
                    Some(promotion) => {
                        (promotion.promote)()
                            .map_err(|error| maho_ext_api::ToolError::Message(error.to_string()))?;
                        (promotion.full.execute)(call).await
                    }
                    None => Ok(ToolResult::text(format!(
                        "{name} is not active. Use tool_search to activate it, then call it."
                    ))),
                }
            })
        }),
    );
    if let Some(full) = forwarded {
        maho_ext_permission_system::dispatch_metadata::register_dispatch_identity(
            &mut definition,
            move |input| {
                maho_ext_permission_system::dispatch_metadata::get_dispatch_identity(&full, input)
            },
        );
    }
    definition.execution_mode = Some(ToolExecutionMode::Parallel);
    definition
}

/// tier-b.ts stub `renderCall`: `theme.fg("toolOutput", `${name} (deferred stub)`)`; no `renderResult`.
pub fn mcp_stub_renderers(name: &str) -> crate::tool_registrar::McpToolRenderers {
    let name = name.to_owned();
    maho_ext_api::ToolRenderers {
        render_call: Some(Arc::new(move |_args, theme, _context| {
            Box::new(maho_tui::components::text::Text::with_padding(
                theme.fg("toolOutput", &format!("{name} (deferred stub)")),
                0,
                0,
            ))
        })),
        render_result: None,
    }
}

pub struct SearchableMcpTool {
    pub name: String,
    pub tool_name: String,
    pub description: Option<String>,
    pub server: String,
}

pub struct McpTierBRegistrationInput {
    pub registered_entries: Vec<McpToolCatalogEntry>,
    pub active_entries: Vec<McpToolCatalogEntry>,
    pub search_mode: bool,
    pub proxy_gateways: Vec<(String, Vec<McpToolCatalogEntry>)>,
    pub utility_tools: Vec<ToolDefinition>,
    pub settings: McpSettings,
    pub agent_dir: std::path::PathBuf,
    pub artifacts: Arc<McpOutputArtifacts>,
    pub output_guard: Option<OutputGuardSettings>,
    /// tier-b.ts `previous`: this session's last registration, offered for a server change only.
    pub previous: Option<McpTierBPrevious>,
}

/// tier-b.ts `RegisteredTool`: a prepared full definition and the catalog entry it was built from.
#[derive(Clone)]
pub struct McpRegisteredTool {
    pub server: String,
    pub tool: String,
    pub full: ToolDefinition,
}

/// The parts of a previous registration a server change may reuse (tier-b.ts `input.previous`).
///
/// DIVERGENCE: upstream reuses a definition whose catalog entry is the same object; the native catalog
/// entries are values, so a definition is reused when its server kept its catalog (`reused_servers`) and
/// the name still maps to the same server tool.
#[derive(Clone, Default)]
pub struct McpTierBPrevious {
    pub tools: BTreeMap<String, McpRegisteredTool>,
    /// Proxy gateway name per server.
    pub gateways: BTreeMap<String, String>,
    /// Names still registered as stubs.
    pub stubbed: BTreeSet<String>,
    /// Servers whose catalog and connection did not change since that registration.
    pub reused_servers: BTreeSet<String>,
}

pub struct McpTierBRegistration {
    pub searchable: Vec<SearchableMcpTool>,
    pub activate: FeederActivate,
    pub tools: BTreeMap<String, McpRegisteredTool>,
    pub gateways: BTreeMap<String, String>,
    pub stubbed: Arc<Mutex<BTreeSet<String>>>,
}
impl McpTierBRegistration {
    /// The reusable parts of this registration for a later server change.
    pub fn previous(&self, reused_servers: BTreeSet<String>) -> McpTierBPrevious {
        McpTierBPrevious {
            tools: self.tools.clone(),
            gateways: self.gateways.clone(),
            stubbed: poisoned(&self.stubbed).clone(),
            reused_servers,
        }
    }
}

#[derive(Default)]
pub struct McpTierBRegistry {
    /// Every name MCP has registered on this session. Ownership is proven by this record, never by
    /// naming convention: another extension may register `mcp_`-prefixed tools of its own (senpi#8546).
    pub owned_names: BTreeSet<String>,
    pub managed_names: BTreeSet<String>,
    pub promoted_names: Option<Arc<Mutex<BTreeSet<String>>>>,
    /// Set by a server-change refresh and consumed by the next registration (service.ts `#registerDirectTools(
    /// binding, previous)`): unchanged servers keep their definitions instead of being registered again.
    pub previous: Option<crate::expose::session::McpSessionReuse>,
}

fn union_stable(current: &[String], added: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    current
        .iter()
        .chain(added.iter())
        .filter(|name| seen.insert((*name).clone()))
        .cloned()
        .collect()
}

pub fn register_mcp_tier_b_tools(
    registrar: Arc<dyn McpToolRegistrar>,
    input: McpTierBRegistrationInput,
    tool_search: Option<&mut ToolSearchService>,
    registry: &mut McpTierBRegistry,
    warn: Option<Arc<dyn Fn(String) + Send + Sync>>,
) -> Result<McpTierBRegistration, ExtensionFailure> {
    let _ = warn;
    if input.search_mode && tool_search.is_none() {
        return Err(ExtensionFailure::new(
            "MCP search-mode exposure requires the shared tool_search service; the host tool-search wiring is unresolved, so no MCP catalog was fed or activated.",
        ));
    }
    let named = map_mcp_catalog_names(&input.registered_entries);
    let previous = input.previous.as_ref();
    // tier-b.ts: a name whose prior registration came from the same catalog entry keeps its prepared
    // definition (`prior?.entry === entry ? prior : prepareTool(entry, name)`).
    let mut tools: BTreeMap<String, McpRegisteredTool> = BTreeMap::new();
    let mut reused: BTreeSet<String> = BTreeSet::new();
    let mut searchable: Vec<SearchableMcpTool> = Vec::new();
    let mut documents: Vec<ToolSearchDocument> = Vec::new();
    for named in named {
        let prior = previous
            .filter(|previous| previous.reused_servers.contains(&named.entry.server))
            .and_then(|previous| previous.tools.get(&named.name))
            .filter(|prior| prior.server == named.entry.server && prior.tool == named.entry.tool);
        searchable.push(SearchableMcpTool {
            name: named.name.clone(),
            tool_name: named.entry.tool.clone(),
            description: named.entry.description.clone(),
            server: named.entry.server.clone(),
        });
        documents.push(ToolSearchDocument {
            name: named.name.clone(),
            label: named.entry.tool.clone(),
            aliases: vec![named.entry.tool.clone()],
            description: named.entry.description.clone(),
            search_text: None,
            keywords: Vec::new(),
            source: ToolSearchSource::Mcp,
            group: named.entry.server.clone(),
            owner_label: named.entry.server.clone(),
            registration_id: derive_mcp_registration_id(&named.entry.server, &named.entry.tool),
        });
        let tool = match prior {
            Some(prior) => {
                reused.insert(named.name.clone());
                prior.clone()
            }
            None => McpRegisteredTool {
                server: named.entry.server.clone(),
                tool: named.entry.tool.clone(),
                full: create_mcp_tool_definition(
                    named.entry,
                    &named.name,
                    McpGuardDefaults {
                        agent_dir: input.agent_dir.clone(),
                        artifacts: input.artifacts.clone(),
                        output_guard: input.output_guard.clone(),
                    },
                ),
            },
        };
        tools.insert(named.name, tool);
    }
    let full_by_name: Arc<BTreeMap<String, ToolDefinition>> = Arc::new(
        tools
            .iter()
            .map(|(name, tool)| (name.clone(), tool.full.clone()))
            .collect(),
    );
    let mut gateway_names: Vec<String> = Vec::new();
    let mut server_gateway_names: Vec<String> = Vec::new();
    let mut gateways: BTreeMap<String, String> = BTreeMap::new();
    for (server, entries) in &input.proxy_gateways {
        // tier-b.ts: an unchanged server's gateway stays registered under its name.
        let prior = previous
            .filter(|previous| previous.reused_servers.contains(server))
            .and_then(|previous| previous.gateways.get(server))
            .cloned();
        let name = match prior {
            Some(name) => name,
            None => {
                let tool = create_mcp_proxy_tool(
                    server,
                    entries,
                    input.agent_dir.clone(),
                    input.artifacts.clone(),
                    input.output_guard.clone(),
                );
                let renderers = mcp_proxy_renderers(&tool.name);
                let name = tool.name.clone();
                registrar.register_tool_with_renderers(tool, renderers)?;
                name
            }
        };
        gateways.insert(server.clone(), name.clone());
        server_gateway_names.push(name.clone());
        gateway_names.push(name);
    }
    for tool in &input.utility_tools {
        registrar.register_tool(tool.clone())?;
        gateway_names.push(tool.name.clone());
    }
    let active_mcp_names: Vec<String> = map_mcp_catalog_names(&input.active_entries)
        .into_iter()
        .map(|named| named.name)
        .chain(gateway_names.iter().cloned())
        .collect();
    let managed_names: BTreeSet<String> = tools
        .keys()
        .cloned()
        .chain(gateway_names.iter().cloned())
        .collect();
    registry.managed_names = managed_names.clone();
    let stub_swap = input.search_mode && input.settings.stub_swap == Some(true);
    let registered_names: Arc<BTreeSet<String>> = Arc::new(tools.keys().cloned().collect());
    let catalog_names: Arc<Mutex<BTreeSet<String>>> = Arc::new(Mutex::new(BTreeSet::new()));
    let stubbed: Arc<Mutex<BTreeSet<String>>> = Arc::new(Mutex::new(BTreeSet::new()));
    let promoted: Arc<Mutex<BTreeSet<String>>> = registry
        .promoted_names
        .get_or_insert_with(|| Arc::new(Mutex::new(BTreeSet::new())))
        .clone();
    let activate: FeederActivate = {
        let registrar = registrar.clone();
        let full_by_name = full_by_name.clone();
        let registered_names = registered_names.clone();
        let catalog_names = catalog_names.clone();
        let stubbed = stubbed.clone();
        let promoted = promoted.clone();
        Arc::new(move |names: &[String]| {
            let mut seen = BTreeSet::new();
            let known: Vec<String> = names
                .iter()
                .filter(|name| registered_names.contains(*name) && seen.insert((*name).clone()))
                .cloned()
                .collect();
            if known.is_empty() {
                return Ok(());
            }
            if stub_swap {
                for name in &known {
                    let is_stub = poisoned(&stubbed).contains(name);
                    if is_stub && let Some(full) = full_by_name.get(name) {
                        registrar
                            .register_tool_with_renderers(full.clone(), mcp_tool_renderers(name))?;
                        poisoned(&stubbed).remove(name);
                        poisoned(&promoted).insert(name.clone());
                    }
                }
            }
            let current = registrar.get_active_tools()?;
            let catalog = poisoned(&catalog_names).clone();
            registrar.set_active_tools(order_active_set(
                &union_stable(&current, &known),
                &current,
                &catalog,
            ))
        })
    };
    if let Some(service) = tool_search {
        service.feed(
            if input.search_mode {
                documents
            } else {
                Vec::new()
            },
            activate.clone(),
        )?;
        for document in service.get_catalog()? {
            poisoned(&catalog_names).insert(document.name);
        }
    }
    {
        let mut catalog = poisoned(&catalog_names);
        for name in tools.keys() {
            catalog.insert(name.clone());
        }
        for name in &server_gateway_names {
            catalog.insert(name.clone());
        }
    }
    let reference = registrar.get_active_tools()?;
    // MCP owns only names it registered on this session; one it no longer manages is stale.
    // The session never keeps an unregistered name active, so this record covers every stale
    // MCP name, and a tool another extension registered stays a base tool whatever its name.
    let current_base: Vec<String> = reference
        .iter()
        .filter(|name| !registry.owned_names.contains(*name) && !managed_names.contains(*name))
        .cloned()
        .collect();
    registry.owned_names.extend(managed_names.iter().cloned());
    // stubSwap: every search-mode tool is registered as a tiny stub and kept active so the tools array is
    // length-stable; direct and promoted tools stay full. Without stubSwap every tool registers in full.
    let direct_active: BTreeSet<String> = active_mcp_names.iter().cloned().collect();
    let promoted_snapshot: BTreeSet<String> = poisoned(&promoted).clone();
    let mut to_register: Vec<(
        ToolDefinition,
        Option<crate::tool_registrar::McpToolRenderers>,
    )> = Vec::new();
    for (name, tool) in &tools {
        let stub = stub_swap && !direct_active.contains(name) && !promoted_snapshot.contains(name);
        if !stub {
            // tier-b.ts: an unchanged full definition that is still registered in full is not registered again.
            if reused.contains(name)
                && previous.is_some_and(|previous| !previous.stubbed.contains(name))
            {
                continue;
            }
            to_register.push((tool.full.clone(), Some(mcp_tool_renderers(name))));
            continue;
        }
        // DIVERGENCE: a stub's promotion goes through this registration's `activate`, so a stub is registered
        // again on every registration instead of being kept from the previous one.
        poisoned(&stubbed).insert(name.clone());
        let activate = activate.clone();
        let promote_name = name.clone();
        to_register.push((
            build_mcp_stub_definition(
                name,
                Some(McpStubPromotion {
                    full: tool.full.clone(),
                    promote: Arc::new(move || activate(std::slice::from_ref(&promote_name))),
                }),
            ),
            Some(mcp_stub_renderers(name)),
        ));
    }
    let intended_mcp_names: Vec<String> = if stub_swap {
        tools.keys().cloned().collect()
    } else {
        active_mcp_names
    };
    let intended = order_active_set(
        &current_base
            .iter()
            .cloned()
            .chain(intended_mcp_names)
            .collect::<Vec<_>>(),
        &reference,
        &poisoned(&catalog_names),
    );
    register_rendered_tools_preserving_active_set_with(
        registrar.as_ref(),
        to_register,
        Some(intended),
    )?;
    Ok(McpTierBRegistration {
        searchable,
        activate,
        tools,
        gateways,
        stubbed,
    })
}
