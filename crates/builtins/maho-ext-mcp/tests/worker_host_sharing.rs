//! senpi test/mcp/worker-host-sharing.test.ts: sessions of one host leasing pooled MCP transports. A shared pool is
//! one connection object, so `Arc::ptr_eq` on the session connections stands in for upstream's process counts.
use crate::support;
use maho_ext_mcp::{
    connection::ServerConnection, host_registry::HostMcpRegistry, service::McpService,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, sync::Arc};

fn set_config(agent_dir: &Path, servers: Value) {
    std::fs::write(
        agent_dir.join("mcp.json"),
        json!({"mcpServers": servers}).to_string(),
    )
    .unwrap();
}

/// A self-contained stdio server (independent of the pinned senpi fixtures) with extra fields merged in.
fn server(extra: Value) -> Value {
    let mut server = json!({
        "command": support::node(),
        "args": ["-e", support::legacy_template_server("[]")],
    });
    if let (Some(server), Some(extra)) = (server.as_object_mut(), extra.as_object()) {
        server.extend(extra.clone());
    }
    server
}

async fn session(
    registry: &Arc<HostMcpRegistry>,
    owner: u64,
    cwd: &Path,
    agent_dir: &Path,
    env: &BTreeMap<String, String>,
) -> McpService {
    let mut service = McpService::new(registry.clone(), owner);
    service
        .attach_session(cwd, agent_dir, env, true, &[])
        .await
        .unwrap();
    service
}

async fn connection(service: &McpService, name: &str) -> Arc<ServerConnection> {
    service.connections[name]
        .entry
        .lock()
        .await
        .connection
        .clone()
}

/// senpi 0992e56cea: a structured `$env` reference keeps its session scope after resolution.
#[tokio::test]
async fn keeps_structured_session_references_private_even_with_identical_resolved_values() {
    for reference in [
        json!({"$env": "SESSION_ID"}),
        json!({"$concat": ["prefix-", {"$env": "SESSION_ID"}]}),
    ] {
        let agent = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        set_config(
            agent.path(),
            json!({"fx": server(json!({"env": {"LABEL": reference}}))}),
        );
        let registry = Arc::new(HostMcpRegistry::default());
        let env = BTreeMap::from([("SESSION_ID".to_owned(), "same".to_owned())]);
        let mut a = session(&registry, 1, cwd.path(), agent.path(), &env).await;
        let mut b = session(&registry, 2, cwd.path(), agent.path(), &env).await;
        assert!(
            !Arc::ptr_eq(&connection(&a, "fx").await, &connection(&b, "fx").await),
            "{reference}"
        );
        a.dispose().await.unwrap();
        b.dispose().await.unwrap();
        registry.dispose().await.unwrap();
    }
}
