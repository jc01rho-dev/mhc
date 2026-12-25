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

/// A session opened with `kind: "worker"` (senpi `pi.sessionKind`).
async fn worker(
    registry: &Arc<HostMcpRegistry>,
    owner: u64,
    cwd: &Path,
    agent_dir: &Path,
) -> McpService {
    let mut service = McpService::new(registry.clone(), owner);
    service.set_session_kind(maho_ext_api::SessionKind::Worker);
    service
        .attach_session(cwd, agent_dir, &BTreeMap::new(), true, &[])
        .await
        .unwrap();
    service
}

async fn pid(service: &McpService, name: &str) -> u32 {
    service.connect_server(name).await.unwrap();
    connection(service, name).await.get_root_pid().unwrap()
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

// senpi#8654: task workers in one RPC host share one transport per launch identity and directory.
#[tokio::test]
async fn starts_one_pool_per_launch_identity_for_concurrent_workers() {
    let agent = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cwd_text = cwd.path().to_string_lossy().into_owned();
    let pid_file = cwd.path().join("server.pid").to_string_lossy().into_owned();
    let mut local = server(json!({}));
    local["args"].as_array_mut().unwrap().push(json!(pid_file));
    set_config(
        agent.path(),
        json!({
            "fx": server(json!({"env": {"OMO_AST_GREP_PROJECT_CWD": cwd_text}})),
            "local": local,
        }),
    );
    let registry = Arc::new(HostMcpRegistry::default());
    let mut workers = Vec::new();
    for owner in 1..=3 {
        workers.push(worker(&registry, owner, cwd.path(), agent.path()).await);
    }
    let fx = connection(&workers[0], "fx").await;
    let local = connection(&workers[0], "local").await;
    assert!(!Arc::ptr_eq(&fx, &local));
    for service in &workers[1..] {
        assert!(Arc::ptr_eq(&fx, &connection(service, "fx").await));
        assert!(Arc::ptr_eq(&local, &connection(service, "local").await));
    }
    // An interactive session keeps a directory-bound server to itself.
    let mut interactive = session(&registry, 4, cwd.path(), agent.path(), &BTreeMap::new()).await;
    assert!(!Arc::ptr_eq(&fx, &connection(&interactive, "fx").await));
    interactive.dispose().await.unwrap();
    for mut service in workers {
        service.dispose().await.unwrap();
    }
    registry.dispose().await.unwrap();
}

#[tokio::test]
async fn keeps_the_original_process_across_worker_exits_and_a_later_attach() {
    let agent = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cwd_text = cwd.path().to_string_lossy().into_owned();
    set_config(
        agent.path(),
        json!({"fx": server(json!({"env": {"PROJECT_CWD": cwd_text}}))}),
    );
    let registry = Arc::new(HostMcpRegistry::default());
    let mut first = worker(&registry, 1, cwd.path(), agent.path()).await;
    let pid = pid(&first, "fx").await;
    let mut second = worker(&registry, 2, cwd.path(), agent.path()).await;
    first.dispose().await.unwrap();
    assert!(maho_ext_mcp::process_tree::is_process_alive(pid).await);
    assert_eq!(connection(&second, "fx").await.get_root_pid(), Some(pid));
    second.dispose().await.unwrap();
    let mut third = worker(&registry, 3, cwd.path(), agent.path()).await;
    assert_eq!(connection(&third, "fx").await.get_root_pid(), Some(pid));
    third.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}

// senpi "restarts a crashed server once for all surviving workers" is not ported: it needs the senpi stdio
// fixture's --crash-after/--spawn-counter-file flags and its waitForReconnect helper, which this suite lacks.

#[tokio::test]
async fn reaps_idle_servers_when_the_host_shuts_down() {
    let agent = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    set_config(agent.path(), json!({"fx": server(json!({}))}));
    let registry = Arc::new(HostMcpRegistry::default());
    let mut child = worker(&registry, 1, cwd.path(), agent.path()).await;
    let pid = pid(&child, "fx").await;
    child.dispose().await.unwrap();
    assert!(maho_ext_mcp::process_tree::is_process_alive(pid).await);
    // senpi drives this through SessionCommandRouter.dispose -> RpcSessionRegistry.disposeMcp; the fork's rpc host
    // does not own the MCP registry, so the drain is called directly.
    registry.shutdown().await.unwrap();
    assert!(!maho_ext_mcp::process_tree::is_process_alive(pid).await);
    assert!(registry.ensure_open().is_err());
    assert!(registry.detach("fx", 1).await.is_ok());
    let mut late = McpService::new(registry.clone(), 2);
    late.set_session_kind(maho_ext_api::SessionKind::Worker);
    assert!(
        late.attach_session(cwd.path(), agent.path(), &BTreeMap::new(), true, &[])
            .await
            .is_err()
    );
}

#[tokio::test]
async fn separates_worker_directories_and_session_dependent_declarations() {
    let agent = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let cwd_text = cwd.path().to_string_lossy().into_owned();
    set_config(
        agent.path(),
        json!({
            "fx": server(json!({"env": {"PROJECT_CWD": cwd_text}})),
            "private": server(json!({"env": {"PROJECT_CWD": cwd_text, "LABEL": "${SESSION_ID:-private}"}})),
        }),
    );
    let registry = Arc::new(HostMcpRegistry::default());
    let mut first = worker(&registry, 1, cwd.path(), agent.path()).await;
    let mut second = worker(&registry, 2, cwd.path(), agent.path()).await;
    let mut elsewhere = worker(&registry, 3, other.path(), agent.path()).await;
    assert!(Arc::ptr_eq(
        &connection(&first, "fx").await,
        &connection(&second, "fx").await
    ));
    assert!(!Arc::ptr_eq(
        &connection(&first, "fx").await,
        &connection(&elsewhere, "fx").await
    ));
    assert!(!Arc::ptr_eq(
        &connection(&first, "private").await,
        &connection(&second, "private").await
    ));
    for service in [&mut first, &mut second, &mut elsewhere] {
        service.dispose().await.unwrap();
    }
    registry.dispose().await.unwrap();
}

/// senpi#8856: an untrusted session attaching to the same project never retires a trusted session's servers.
#[tokio::test]
async fn an_untrusted_peer_leaves_a_trusted_sessions_project_server_running() {
    let agent = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::create_dir(cwd.path().join(".omo")).unwrap();
    set_config(&cwd.path().join(".omo"), json!({"fx": server(json!({}))}));
    let registry = Arc::new(HostMcpRegistry::default());
    let env = BTreeMap::new();
    let mut trusted = session(&registry, 1, cwd.path(), agent.path(), &env).await;
    let running = pid(&trusted, "fx").await;
    let mut untrusted = McpService::new(registry.clone(), 2);
    untrusted
        .attach_session(cwd.path(), agent.path(), &env, false, &[])
        .await
        .unwrap();
    assert!(!untrusted.connections.contains_key("fx"));
    assert_eq!(pid(&trusted, "fx").await, running);
    untrusted.dispose().await.unwrap();
    assert!(maho_ext_mcp::process_tree::is_process_alive(running).await);
    assert_eq!(pid(&trusted, "fx").await, running);
    trusted.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}
