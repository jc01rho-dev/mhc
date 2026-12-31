use crate::support;
use maho_ext_mcp::resources::*;
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
#[test]
fn binary_resource_preserves_placeholder_size() {
    assert_eq!(
        flatten_resource_contents(&[
            json!({"blob":"QUFBQQ==","mimeType":"image/png","uri":"fake://bin"})
        ]),
        "[binary resource fake://bin (image/png), ~6 bytes]"
    );
}
#[tokio::test]
async fn unknown_mentions_remain_unchanged_with_notice() {
    let result = expand_mcp_resource_mentions("See @mcp:nope/some://uri now", &[])
        .await
        .unwrap();
    assert!(!result.changed);
    assert_eq!(result.text, "See @mcp:nope/some://uri now");
    assert_eq!(result.notices.len(), 1);
}
#[tokio::test]
async fn malformed_mentions_pass_through() {
    let result = expand_mcp_resource_mentions("See @mcp:missing-slash now", &[])
        .await
        .unwrap();
    assert!(!result.changed);
    assert!(result.notices.is_empty());
}
#[tokio::test]
async fn utility_tools_list_and_read_the_real_server() {
    use maho_ext_api::{AbortSignal, ToolCall, ToolContent};
    use maho_ext_mcp::{
        catalog::collect_client_pages, config_schema::*, guard::output_guard::McpOutputArtifacts,
        log::McpLogger, transport::*,
    };
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };
    // Given a connected fixture exposing a resource.
    let root = tempfile::tempdir().unwrap();
    let config = McpServerConfig {
        transport: Some(Transport::Stdio),
        command: Some(support::node()),
        args: Some(vec![
            support::senpi("packages/coding-agent/test/mcp/fixtures/stdio-server.ts"),
            "--tools".into(),
            "1".into(),
        ]),
        connect_timeout_ms: Some(5000.0),
        ..Default::default()
    };
    let transport = create_mcp_transport(
        "fx",
        &config,
        None,
        Arc::new(Mutex::new(McpLogger::new("fx", root.path(), None).unwrap())),
    )
    .unwrap();
    let client = connect_mcp_transport(&transport).await.unwrap();
    let resources = collect_client_pages(
        &client,
        "resources/list",
        "resources",
        Duration::from_secs(3),
    )
    .await
    .unwrap()
    .items;
    let artifacts = Arc::new(McpOutputArtifacts::default());
    ensure_mcp_resource_subscriptions(client.clone(), &resources, Duration::from_secs(3)).await;
    assert!(client.resource_subscriptions.lock().await.is_empty());
    ensure_mcp_resource_subscriptions(client.clone(), &resources, Duration::from_secs(3)).await;
    assert!(client.resource_subscriptions.lock().await.is_empty());
    let server = McpResourceServer {
        server: "fx".into(),
        client,
        agent_dir: root.path().into(),
        artifacts: artifacts.clone(),
        output_guard: None,
        request_timeout: Duration::from_secs(3),
        resources,
        resource_templates: Vec::new(),
        connection: None,
        request_origin: None,
        ensure_fresh: None,
    };
    let tools = create_mcp_resource_tools(Arc::new(move || vec![server.clone()]));
    let call = |params| ToolCall {
        id: "resource",
        params,
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    };
    // When the native utility definitions list and read the resource.
    let list = (tools[0].execute)(call(json!({"server":"fx"})))
        .await
        .unwrap();
    let read = (tools[1].execute)(call(json!({"server":"fx","uri":"fixture://resource/one"})))
        .await
        .unwrap();
    // Then the catalog URI and actual server body are returned.
    assert!(
        matches!(&list.content[0],ToolContent::Text {text,..} if text.contains("@mcp:fx/fixture://resource/one - "))
    );
    assert_eq!(list.details.unwrap()["tool"], "mcp_list_resources");
    assert!(
        matches!(&read.content[0],ToolContent::Text {text,..} if text=="resource body for fixture://resource/one")
    );
    shutdown_mcp_transport(&transport).await.unwrap();
    artifacts.cleanup().unwrap();
}
#[tokio::test]
async fn utility_read_rejects_unknown_servers() {
    use maho_ext_api::{AbortSignal, ToolCall};
    // Given an empty resource inventory.
    let tools = create_mcp_resource_tools(std::sync::Arc::new(Vec::new));
    // When reading a resource from an unknown server.
    let read_tool = tools
        .iter()
        .find(|tool| tool.name == "mcp_read_resource")
        .expect("the read tool is always registered");
    let result = (read_tool.execute)(ToolCall {
        id: "missing",
        params: json!({"server":"missing","uri":"fixture://one"}),
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await;
    // Then execution fails instead of returning a fabricated resource.
    assert_eq!(
        result.unwrap_err().to_string(),
        "Unknown MCP server 'missing' for resource fixture://one."
    );
}
#[test]
fn canceled_context_changed_and_timed_out_reads_leave_a_payload_free_notice() {
    use maho_ext_mcp::modern::errors::{McpMrtrError, McpMrtrErrorCode};
    // resources.ts: these MRTR outcomes leave the mention unchanged with one fixed notice.
    for code in [
        McpMrtrErrorCode::Cancelled,
        McpMrtrErrorCode::ContextChanged,
        McpMrtrErrorCode::Timeout,
    ] {
        assert_eq!(
            mcp_mention_failure_notice(&McpMrtrError::new(code).into()),
            "MCP resource request canceled; mention left unchanged."
        );
    }
    // Any other MRTR failure, and every ordinary failure, names its error.
    let other: maho_ext_mcp::errors::McpError =
        McpMrtrError::new(McpMrtrErrorCode::InvalidResult).into();
    assert_eq!(
        mcp_mention_failure_notice(&other),
        format!("@mcp mention left as-is: {other}")
    );
    let plain =
        maho_ext_mcp::errors::McpError::new(maho_ext_mcp::errors::McpErrorKind::ToolExec, "boom");
    assert_eq!(
        mcp_mention_failure_notice(&plain),
        format!("@mcp mention left as-is: {plain}")
    );
}
#[tokio::test]
async fn mention_expansion_redacts_resolved_reference_values() {
    // resources.ts: the expanded text and its notices never carry a resolved reference value.
    let secret = "resources-mention-resolved-secret-4f1c";
    maho_core::config_reference_redaction::remember_resolved_reference_value(secret);
    let result = expand_mcp_resource_mentions(&format!("@mcp:{secret}/some://uri"), &[])
        .await
        .unwrap();
    assert_eq!(
        result.notices,
        vec!["@mcp mention left as-is: unknown server '<redacted>'.".to_owned()]
    );
    assert_eq!(result.text, "@mcp:<redacted>/some://uri");
    assert!(result.changed);
}

/// A connected fixture client with the given templates in the catalog entry: `McpResourceServer::client` needs a
/// real `McpClient`, while the templates themselves come from the catalog.
async fn template_fixture(
    templates: Vec<Value>,
) -> (
    McpResourceServer,
    maho_ext_mcp::transport::McpTransportConnection,
    tempfile::TempDir,
) {
    use maho_ext_mcp::{config_schema::*, log::McpLogger, transport::*};
    let root = tempfile::tempdir().unwrap();
    let config = McpServerConfig {
        transport: Some(Transport::Stdio),
        command: Some(support::node()),
        args: Some(vec![
            support::senpi("packages/coding-agent/test/mcp/fixtures/stdio-server.ts"),
            "--tools".into(),
            "1".into(),
        ]),
        connect_timeout_ms: Some(5000.0),
        ..Default::default()
    };
    let transport = create_mcp_transport(
        "fx",
        &config,
        None,
        Arc::new(Mutex::new(McpLogger::new("fx", root.path(), None).unwrap())),
    )
    .unwrap();
    let client = connect_mcp_transport(&transport).await.unwrap();
    let server = McpResourceServer {
        server: "fx".into(),
        client,
        agent_dir: root.path().into(),
        artifacts: Arc::new(Default::default()),
        output_guard: None,
        request_timeout: Duration::from_secs(3),
        resources: Vec::new(),
        resource_templates: templates,
        connection: None,
        request_origin: None,
        ensure_fresh: None,
    };
    (server, transport, root)
}

// resources.test.ts "lists a server's resource templates with their uriTemplate" (audit D-60).
#[tokio::test]
async fn the_template_tool_lists_uri_templates() {
    use maho_ext_api::{AbortSignal, ToolCall, ToolContent};
    let (server, transport, _root) = template_fixture(vec![json!({
        "uriTemplate": "file:///{path}",
        "name": "File",
        "mimeType": "text/plain",
        "description": "a file",
    })])
    .await;
    let tools = create_mcp_resource_tools(Arc::new(move || vec![server.clone()]));
    let template_tool = tools
        .iter()
        .find(|tool| tool.name == "mcp_list_resource_templates")
        .expect("the template tool is registered");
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
        matches!(&list.content[0], ToolContent::Text { text, .. } if text.contains("file:///{path}") && text.contains("File") && text.contains("(text/plain)"))
    );
    assert_eq!(list.details.unwrap()["tool"], "mcp_list_resource_templates");
    maho_ext_mcp::transport::shutdown_mcp_transport(&transport)
        .await
        .unwrap();
}

// resources.test.ts "registers no template tool when no server lists templates".
#[tokio::test]
async fn no_template_tool_is_registered_without_templates() {
    let (server, transport, _root) = template_fixture(Vec::new()).await;
    let tools = create_mcp_resource_tools(Arc::new(move || vec![server.clone()]));
    assert!(
        !tools
            .iter()
            .any(|tool| tool.name == "mcp_list_resource_templates")
    );
    assert!(tools.iter().any(|tool| tool.name == "mcp_read_resource"));
    maho_ext_mcp::transport::shutdown_mcp_transport(&transport)
        .await
        .unwrap();
}

// Row 69: the catalog collects `resources/templates/list` from the live server, and a non-empty template set
// survives the cache serialize -> normalize round trip under its `resourceTemplates` field name.
#[tokio::test]
async fn templates_are_collected_from_the_server_and_round_trip_the_cache() {
    use maho_ext_mcp::{
        catalog::collect_client_pages,
        catalog_cache::{McpCachedServerCatalog, normalize_cache_file},
        config_schema::*,
        log::McpLogger,
        transport::*,
    };
    let root = tempfile::tempdir().unwrap();
    let config = McpServerConfig {
        transport: Some(Transport::Stdio),
        command: Some(support::node()),
        args: Some(vec![
            "-e".into(),
            support::legacy_template_server(
                r#"[{"uriTemplate":"fixture://template/{id}","name":"fixture-template","mimeType":"text/plain"}]"#,
            ),
        ]),
        connect_timeout_ms: Some(5000.0),
        ..Default::default()
    };
    let transport = create_mcp_transport(
        "fx",
        &config,
        None,
        Arc::new(Mutex::new(McpLogger::new("fx", root.path(), None).unwrap())),
    )
    .unwrap();
    let client = connect_mcp_transport(&transport).await.unwrap();
    let templates = collect_client_pages(
        &client,
        "resources/templates/list",
        "resourceTemplates",
        Duration::from_secs(3),
    )
    .await
    .unwrap()
    .items;
    assert_eq!(templates.len(), 1);
    assert_eq!(templates[0]["uriTemplate"], "fixture://template/{id}");
    let catalog = McpCachedServerCatalog {
        folder_free_hash: None,
        modern: false,
        config_hash: "hash".into(),
        credential_identity: None,
        fetched_at: 1.0,
        tools: Vec::new(),
        resources: Vec::new(),
        resource_templates: templates,
        prompts: Vec::new(),
        instructions: None,
        list_cache_hints: None,
    };
    let cache_value =
        json!({"version": 1, "servers": {"fx": serde_json::to_value(catalog).unwrap()}});
    assert_eq!(
        cache_value["servers"]["fx"]["resourceTemplates"][0]["uriTemplate"],
        "fixture://template/{id}"
    );
    let normalized = normalize_cache_file(&cache_value);
    assert_eq!(
        normalized.servers["fx"].resource_templates[0]["uriTemplate"],
        "fixture://template/{id}"
    );
    shutdown_mcp_transport(&transport).await.unwrap();
}

// Review (MEDIUM): with the scope server not first, the template list still runs under the scoped server's own
// output guard (its agent_dir/artifacts/limits), never the first server's.
#[tokio::test]
async fn scoped_template_list_uses_the_scoped_servers_guard() {
    use maho_ext_api::{AbortSignal, ToolCall, ToolContent};
    use maho_ext_mcp::config_schema::OutputGuardSettings;
    let (first, first_transport, first_root) = template_fixture(vec![
        json!({"uriTemplate": "first://{id}", "name": "First"}),
    ])
    .await;
    let (mut scoped, scoped_transport, scoped_root) = template_fixture(vec![
        json!({"uriTemplate": "scoped://{id}", "name": "Scoped"}),
    ])
    .await;
    // Both fixtures are named `fx`; the scoped one gets its own name so the scope really selects the second entry.
    scoped.server = "scoped".into();
    // The scoped server spills any output over a tiny limit into its own agent_dir; using the first server's
    // guard (or first server's agent_dir) would either not spill or spill to the wrong directory.
    scoped.output_guard = Some(OutputGuardSettings {
        max_bytes: Some(1.0),
        max_lines: Some(1.0),
        max_tokens: None,
    });
    let servers = Arc::new(move || vec![first.clone(), scoped.clone()]);
    let tools = create_mcp_resource_tools(servers);
    let template_tool = tools
        .iter()
        .find(|tool| tool.name == "mcp_list_resource_templates")
        .expect("the template tool is registered");
    let list = (template_tool.execute)(ToolCall {
        id: "t1",
        params: json!({"server": "scoped"}),
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
    .unwrap();
    let ToolContent::Text { text, .. } = &list.content[0] else {
        panic!("template list is text");
    };
    assert!(text.contains("scoped://{id}"), "{text}");
    assert!(!text.contains("first://{id}"), "{text}");
    assert!(text.contains("exceeded outputGuard"), "{text}");
    let spilled = scoped_root.path().join("tmp/mcp-out");
    let spilled_first = first_root.path().join("tmp/mcp-out");
    assert!(
        spilled.is_dir()
            && std::fs::read_dir(&spilled)
                .map(|mut entries| entries.next().is_some())
                .unwrap_or(false),
        "the scoped server's agent_dir holds the spill file"
    );
    assert!(
        !spilled_first.exists(),
        "the first server's agent_dir stays untouched"
    );
    maho_ext_mcp::transport::shutdown_mcp_transport(&first_transport)
        .await
        .unwrap();
    maho_ext_mcp::transport::shutdown_mcp_transport(&scoped_transport)
        .await
        .unwrap();
}
