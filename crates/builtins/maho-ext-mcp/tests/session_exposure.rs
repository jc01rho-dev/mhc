use maho_ext_api::{ExtensionFailure, ToolDefinition};
use maho_ext_mcp::{
    catalog::McpToolCatalogEntry,
    catalog_cache::McpCachedServerCatalog,
    config_schema::*,
    connection::ServerConnection,
    expose::session::{prepare_mcp_session_catalog, register_direct_mcp_tools},
    log::McpLogger,
    service_register::McpServiceRegistrationEntry,
    tool_registrar::McpToolRegistrar,
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

fn entry(server: &str, tool: &str) -> McpToolCatalogEntry {
    McpToolCatalogEntry {
        server: server.into(),
        tool: tool.into(),
        schema: json!({"type":"object"}),
        output_schema: None,
        modern: false,
        description: None,
        annotations: None,
        request_timeout: Duration::from_secs(1),
        client: None,
        runtime: None,
        connection: None,
        ensure_connected: None,
        ensure_fresh: None,
        agent_dir: None,
        artifacts: None,
        output_guard: None,
        request_origin: None,
        invocation: None,
    }
}
fn config() -> ResolvedMcpConfig {
    ResolvedMcpConfig {
        settings: default_settings(),
        diagnostics: vec![],
        servers: BTreeMap::new(),
    }
}
fn server(name: &str, exposure: Exposure) -> ResolvedMcpServer {
    ResolvedMcpServer {
        name: name.into(),
        source: McpServerSource::Global,
        source_path: "mcp.json".into(),
        state: McpServerState::Enabled,
        problem: None,
        transport: Some(Transport::Stdio),
        config_hash: None,
        config: Some(McpServerConfig {
            exposure: Some(exposure),
            ..Default::default()
        }),
    }
}
#[test]
fn empty_catalog_preserves_active_set_unless_refresh_requested() {
    assert!(prepare_mcp_session_catalog(&config(), [], false).is_none());
    assert!(prepare_mcp_session_catalog(&config(), [], true).is_some());
}
#[test]
fn mixed_modes_keep_proxy_catalog_separate_and_only_direct_tools_active() {
    let mut config = config();
    for (name, mode) in [
        ("direct", Exposure::Direct),
        ("search", Exposure::Search),
        ("proxy", Exposure::Proxy),
    ] {
        config.servers.insert(name.into(), server(name, mode));
    }
    let prepared = prepare_mcp_session_catalog(
        &config,
        [
            ("direct".into(), vec![entry("direct", "a")]),
            ("search".into(), vec![entry("search", "b")]),
            ("proxy".into(), vec![entry("proxy", "c")]),
            ("missing".into(), vec![entry("missing", "d")]),
        ],
        false,
    )
    .unwrap();
    assert!(prepared.search_mode);
    assert_eq!(prepared.registered_entries.len(), 2);
    assert_eq!(prepared.active_entries.len(), 1);
    assert_eq!(prepared.active_entries[0].server, "direct");
    assert_eq!(prepared.proxy_gateways[0].0, "proxy");
    assert_eq!(prepared.proxy_gateways[0].1[0].tool, "c");
}
#[test]
fn filtered_empty_server_warns_and_does_not_trigger_registration() {
    let mut config = config();
    let mut resolved = server("fx", Exposure::Search);
    resolved.config.as_mut().unwrap().include_tools = Some(vec!["missing_*".into()]);
    config.servers.insert("fx".into(), resolved);
    assert!(
        prepare_mcp_session_catalog(&config, [("fx".into(), vec![entry("fx", "a")])], false)
            .is_none()
    );
    let refreshed =
        prepare_mcp_session_catalog(&config, [("fx".into(), vec![entry("fx", "a")])], true)
            .unwrap();
    assert_eq!(refreshed.warnings.len(), 1);
    assert_eq!(refreshed.warnings[0].0, "fx");
}

struct TestRegistrar;
impl McpToolRegistrar for TestRegistrar {
    fn get_active_tools(&self) -> Result<Vec<String>, ExtensionFailure> {
        Ok(Vec::new())
    }
    fn set_active_tools(&self, _: Vec<String>) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn register_tool(&self, _: ToolDefinition) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn register_tool_with_renderers(
        &self,
        _: ToolDefinition,
        _: maho_ext_mcp::tool_registrar::McpToolRenderers,
    ) -> Result<(), ExtensionFailure> {
        Ok(())
    }
}

fn registration_entry(
    name: &str,
    root: &std::path::Path,
    cached_catalog: Option<McpCachedServerCatalog>,
) -> McpServiceRegistrationEntry {
    let config = McpServerConfig {
        enabled: Some(true),
        ..Default::default()
    };
    let logger = Arc::new(Mutex::new(McpLogger::new(name, root, None).unwrap()));
    McpServiceRegistrationEntry {
        name: name.into(),
        connection: ServerConnection::new(name, config, None, logger.clone()),
        logger,
        agent_dir: None,
        cached_catalog,
        artifacts: None,
        ensure_fresh: Arc::new(|| Box::pin(async { Ok(()) })),
        ensure_cached_tool_connected: Arc::new(|| Box::pin(async { Ok(()) })),
        request_origin: None,
        bind_presentation: None,
        invocation: None,
    }
}

struct CapturingRegistrar {
    tools: Mutex<Vec<ToolDefinition>>,
}
impl McpToolRegistrar for CapturingRegistrar {
    fn get_active_tools(&self) -> Result<Vec<String>, ExtensionFailure> {
        Ok(Vec::new())
    }
    fn set_active_tools(&self, _: Vec<String>) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn register_tool(&self, tool: ToolDefinition) -> Result<(), ExtensionFailure> {
        self.tools.lock().unwrap().push(tool);
        Ok(())
    }
    fn register_tool_with_renderers(
        &self,
        tool: ToolDefinition,
        _: maho_ext_mcp::tool_registrar::McpToolRenderers,
    ) -> Result<(), ExtensionFailure> {
        self.register_tool(tool)
    }
}

/// Review (MEDIUM): a server collected under `resourceTemplates` survives the cache round trip and reaches the
/// session as a resource server whose template list tool shows the collected template.
#[tokio::test]
async fn collected_templates_reach_the_session_through_the_cache_round_trip() {
    use maho_ext_api::{AbortSignal, ToolCall, ToolContent};
    use maho_ext_mcp::catalog_cache::{
        McpCachedServerCatalog, normalize_cache_file, write_mcp_cached_server,
    };
    let root = tempfile::tempdir().unwrap();
    let collected = McpCachedServerCatalog {
        folder_free_hash: None,
        modern: false,
        config_hash: "hash".into(),
        credential_identity: None,
        fetched_at: 1.0,
        tools: vec![json!({"name": "present", "inputSchema": {"type": "object"}})],
        resources: Vec::new(),
        resource_templates: vec![
            json!({"uriTemplate": "fixture://template/{id}", "name": "Fixture"}),
        ],
        prompts: Vec::new(),
        instructions: None,
        list_cache_hints: None,
    };
    write_mcp_cached_server(root.path(), "fx", collected).unwrap();
    let file = std::fs::read_to_string(root.path().join("cache/mcp-cache.json")).unwrap();
    assert!(file.contains("resourceTemplates"), "{file}");
    let normalized =
        normalize_cache_file(&serde_json::from_str::<serde_json::Value>(&file).unwrap());
    let mut config = config();
    config
        .servers
        .insert("fx".into(), server("fx", Exposure::Direct));
    let registrar = Arc::new(CapturingRegistrar {
        tools: Mutex::new(Vec::new()),
    });
    let mut entry = registration_entry("fx", root.path(), Some(normalized.servers["fx"].clone()));
    // A resource server is built only over a live client, so the cached entry rides a connected legacy server.
    let connection = ServerConnection::new(
        "fx",
        McpServerConfig {
            enabled: Some(true),
            transport: Some(Transport::Stdio),
            command: Some(crate::support::node()),
            args: Some(vec![
                "-e".into(),
                crate::support::legacy_template_server("[]"),
            ]),
            connect_timeout_ms: Some(5000.0),
            ..Default::default()
        },
        None,
        entry.logger.clone(),
    );
    connection
        .connect()
        .await
        .expect("the legacy server connects");
    entry.connection = connection.clone();
    let mut registry = maho_ext_mcp::expose::tier_b::McpTierBRegistry::default();
    let registration = register_direct_mcp_tools(
        registrar.clone(),
        &config,
        vec![entry],
        None,
        &mut registry,
        false,
    )
    .await
    .unwrap()
    .expect("the cached server registers");
    assert!(registration.resource_servers.iter().any(|entry| {
        entry.server == "fx"
            && entry
                .resource_templates
                .iter()
                .any(|template| template["uriTemplate"] == "fixture://template/{id}")
    }));
    let template_tool = registrar
        .tools
        .lock()
        .unwrap()
        .iter()
        .find(|tool| tool.name == "mcp_list_resource_templates")
        .expect("the template tool is registered for the cached server")
        .clone();
    let list = (template_tool.execute)(ToolCall {
        id: "t1",
        params: json!({"server": "fx"}),
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
    .unwrap();
    assert!(
        matches!(&list.content[0], ToolContent::Text { text, .. } if text.contains("fixture://template/{id}"))
    );
    connection.dispose().await.expect("dispose");
}

#[tokio::test]
async fn unconnected_server_without_cache_does_not_log_filter_warning() {
    let root = tempfile::tempdir().unwrap();
    let entry = registration_entry("fx", root.path(), None);
    let logger = entry.logger.clone();
    let mut config = config();
    config
        .servers
        .insert("fx".into(), server("fx", Exposure::Direct));
    let mut registry = maho_ext_mcp::expose::tier_b::McpTierBRegistry::default();
    let result = register_direct_mcp_tools(
        Arc::new(TestRegistrar),
        &config,
        vec![entry],
        None,
        &mut registry,
        false,
    )
    .await
    .unwrap();
    assert!(result.is_none());
    let lines = logger.lock().unwrap().get_ring_buffer();
    assert!(
        lines
            .iter()
            .all(|line| { !line.contains("<unknown>") && !line.contains("0 exposed tools") })
    );
}

#[tokio::test]
async fn cached_server_filtered_to_zero_still_logs_server_name_warning() {
    let root = tempfile::tempdir().unwrap();
    let cached = McpCachedServerCatalog {
        folder_free_hash: None,
        modern: false,
        config_hash: "hash".into(),
        credential_identity: None,
        fetched_at: 0.0,
        tools: vec![json!({"name":"present", "inputSchema":{"type":"object"}})],
        resources: vec![],
        resource_templates: Vec::new(),
        prompts: vec![],
        instructions: None,
        list_cache_hints: None,
    };
    let entry = registration_entry("fx", root.path(), Some(cached));
    let logger = entry.logger.clone();
    let mut config = config();
    let mut resolved = server("fx", Exposure::Direct);
    resolved.config.as_mut().unwrap().include_tools = Some(vec!["missing_*".into()]);
    config.servers.insert("fx".into(), resolved);
    let mut registry = maho_ext_mcp::expose::tier_b::McpTierBRegistry::default();
    let _ = register_direct_mcp_tools(
        Arc::new(TestRegistrar),
        &config,
        vec![entry],
        None,
        &mut registry,
        false,
    )
    .await
    .unwrap();
    let lines = logger.lock().unwrap().get_ring_buffer();
    assert!(lines.iter().any(|line| {
        line.contains("MCP server fx has 0 exposed tools after includeTools/excludeTools filters.")
    }));
}

fn cached_tool(tool: &str) -> McpCachedServerCatalog {
    McpCachedServerCatalog {
        folder_free_hash: None,
        modern: false,
        config_hash: "hash".into(),
        credential_identity: None,
        fetched_at: 0.0,
        tools: vec![json!({"name": tool, "inputSchema": {"type": "object"}})],
        resources: vec![],
        resource_templates: Vec::new(),
        prompts: vec![],
        instructions: None,
        list_cache_hints: None,
    }
}

fn two_direct_servers() -> ResolvedMcpConfig {
    let mut config = config();
    for name in ["changing", "stable"] {
        config
            .servers
            .insert(name.into(), server(name, Exposure::Direct));
    }
    config
}

fn registered_names(registrar: &CapturingRegistrar) -> Vec<String> {
    registrar
        .tools
        .lock()
        .unwrap()
        .iter()
        .map(|tool| tool.name.clone())
        .collect()
}

/// senpi 74de0e55ae (8611-idle-catalog.test.ts "publishes a changed server without registering the other
/// server's tools again"): a server change republishes the changed server and keeps the unchanged server's
/// definitions registered as they were.
#[tokio::test]
async fn changed_server_publishes_without_registering_the_unchanged_server_again() {
    let root = tempfile::tempdir().unwrap();
    let config = two_direct_servers();
    let registrar = Arc::new(CapturingRegistrar {
        tools: Mutex::new(Vec::new()),
    });
    let mut registry = maho_ext_mcp::expose::tier_b::McpTierBRegistry::default();
    let changing = registration_entry("changing", root.path(), Some(cached_tool("fixture")));
    let stable = registration_entry("stable", root.path(), Some(cached_tool("fixture")));
    let (changing_connection, stable_connection) =
        (changing.connection.clone(), stable.connection.clone());
    let first = register_direct_mcp_tools(
        registrar.clone(),
        &config,
        vec![changing, stable],
        None,
        &mut registry,
        false,
    )
    .await
    .unwrap()
    .expect("both cached servers register");
    let names = registered_names(&registrar);
    assert!(
        names.contains(&"mcp_changing_fixture".to_owned()),
        "{names:?}"
    );
    assert!(
        names.contains(&"mcp_stable_fixture".to_owned()),
        "{names:?}"
    );
    registrar.tools.lock().unwrap().clear();

    let mut changing = registration_entry("changing", root.path(), Some(cached_tool("updated")));
    changing.connection = changing_connection;
    let mut stable = registration_entry("stable", root.path(), Some(cached_tool("fixture")));
    stable.connection = stable_connection;
    registry.previous = Some(first.reuse());
    let second = register_direct_mcp_tools(
        registrar.clone(),
        &config,
        vec![changing, stable],
        None,
        &mut registry,
        false,
    )
    .await
    .unwrap()
    .expect("the changed catalog registers");
    let names = registered_names(&registrar);
    assert!(
        names.contains(&"mcp_changing_updated".to_owned()),
        "{names:?}"
    );
    assert!(
        !names.contains(&"mcp_stable_fixture".to_owned()),
        "{names:?}"
    );
    assert!(
        second
            .registered_tools
            .contains(&"mcp_stable_fixture".to_owned())
    );
    assert_eq!(
        second.registered_identities.get("stable"),
        first.registered_identities.get("stable")
    );
    // The previous registration is consumed: a later registration builds every definition again.
    assert!(registry.previous.is_none());
}

/// session.ts: a definition is reused only for the same connection; a replaced connection registers again.
#[tokio::test]
async fn replaced_connection_registers_its_definitions_again() {
    let root = tempfile::tempdir().unwrap();
    let config = two_direct_servers();
    let registrar = Arc::new(CapturingRegistrar {
        tools: Mutex::new(Vec::new()),
    });
    let mut registry = maho_ext_mcp::expose::tier_b::McpTierBRegistry::default();
    let changing = registration_entry("changing", root.path(), Some(cached_tool("fixture")));
    let stable = registration_entry("stable", root.path(), Some(cached_tool("fixture")));
    let changing_connection = changing.connection.clone();
    let first = register_direct_mcp_tools(
        registrar.clone(),
        &config,
        vec![changing, stable],
        None,
        &mut registry,
        false,
    )
    .await
    .unwrap()
    .expect("both cached servers register");
    registrar.tools.lock().unwrap().clear();

    let mut changing = registration_entry("changing", root.path(), Some(cached_tool("updated")));
    changing.connection = changing_connection;
    let stable = registration_entry("stable", root.path(), Some(cached_tool("fixture")));
    registry.previous = Some(first.reuse());
    register_direct_mcp_tools(
        registrar.clone(),
        &config,
        vec![changing, stable],
        None,
        &mut registry,
        false,
    )
    .await
    .unwrap()
    .expect("the changed catalog registers");
    let names = registered_names(&registrar);
    assert!(
        names.contains(&"mcp_changing_updated".to_owned()),
        "{names:?}"
    );
    assert!(
        names.contains(&"mcp_stable_fixture".to_owned()),
        "{names:?}"
    );
}

// 8611-idle-catalog.test.ts "stays idle for 30 seconds after a zero-TTL tools and prompts update" and
// "refreshes expired prompts on command lookup, never during registration" are not ported: the fork has no
// prompt-access path that schedules a refresh (senpi 3abc4713e6 noteMcpListAccess). The list `ttlMs` expiry
// itself is enforced where the cached catalog is read (get_valid_cached_server).
