use maho_ext_mcp::{config_schema::*, connection::*, host_registry::*, log::McpLogger};
use std::sync::{Arc, Mutex};
#[tokio::test]
async fn sharing_preserves_the_connection_until_the_last_owner_detaches() {
    let root = tempfile::tempdir().unwrap();
    let registry = HostMcpRegistry::default();
    let first = registry
        .attach(
            "key",
            1,
            || {
                ServerConnection::new(
                    "server",
                    McpServerConfig {
                        enabled: Some(true),
                        ..Default::default()
                    },
                    None,
                    Arc::new(Mutex::new(
                        McpLogger::new("server", root.path(), None).unwrap(),
                    )),
                )
            },
            true,
        )
        .unwrap();
    let second = registry
        .attach(
            "key",
            2,
            || panic!("shared entry should avoid factory"),
            true,
        )
        .unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(registry.size(), 1);
    registry.detach("key", 1).await.unwrap();
    assert_eq!(first.state(), ServerConnectionState::Idle);
    registry.detach("key", 2).await.unwrap();
    assert_eq!(first.state(), ServerConnectionState::Disabled);
    assert_eq!(registry.size(), 0);
}
#[tokio::test]
async fn duplicate_owner_attach_is_reference_counted() {
    let root = tempfile::tempdir().unwrap();
    let registry = HostMcpRegistry::default();
    registry
        .attach(
            "key",
            1,
            || {
                ServerConnection::new(
                    "server",
                    McpServerConfig::default(),
                    None,
                    Arc::new(Mutex::new(
                        McpLogger::new("server", root.path(), None).unwrap(),
                    )),
                )
            },
            false,
        )
        .unwrap();
    registry
        .attach(
            "key",
            1,
            || panic!("owned entry should avoid factory"),
            false,
        )
        .unwrap();
    registry.detach("key", 1).await.unwrap();
    assert_eq!(registry.size(), 1);
    assert_eq!(registry.for_each_owner("key"), vec![1]);
    registry.detach("key", 1).await.unwrap();
    assert_eq!(registry.size(), 0);
    assert!(matches!(
        registry.detach("key", 1).await,
        Err(RegistryDetachError::Owner(HostMcpRegistryError {
            code: "unknown_owner",
            ..
        }))
    ));
}
async fn project_config(root: &std::path::Path, server: &str) -> McpServerConfig {
    let skill = root.join("SKILL.md");
    std::fs::write(
        &skill,
        format!("---\nname: fixture\nmcp:\n  {server}:\n    command: synthetic-command\n---\n"),
    )
    .unwrap();
    let declarations =
        maho_ext_mcp::skills::parse_skill_mcp_declarations(&[maho_ext_mcp::skills::SkillLike {
            name: "fixture".into(),
            file_path: skill,
            base_dir: root.into(),
            scope: Some("project".into()),
            ..Default::default()
        }])
        .await;
    maho_ext_mcp::project_skill_policy::prepare_project_skill_server(
        server,
        &declarations.servers[server],
        root,
        root,
        true,
        &Default::default(),
        None,
    )
    .await
    .unwrap()
    .config
    .unwrap()
}
// host-registry.ts invalidateIdentity (#3796): only connections admitted by that identity renew.
#[tokio::test]
async fn invalidate_identity_bumps_only_connections_of_that_identity() {
    let first_root = tempfile::tempdir().unwrap();
    let other_root = tempfile::tempdir().unwrap();
    let first_config = project_config(first_root.path(), "probe").await;
    let other_config = project_config(other_root.path(), "probe").await;
    let identity = maho_ext_mcp::project_skill_policy::get_project_mcp_authority(&first_config)
        .unwrap()
        .identity
        .clone();
    let registry = HostMcpRegistry::default();
    let logger = || {
        Arc::new(Mutex::new(
            McpLogger::new("probe", first_root.path(), None).unwrap(),
        ))
    };
    let first = registry
        .attach(
            "first",
            1,
            || ServerConnection::new("probe", first_config.clone(), None, logger()),
            false,
        )
        .unwrap();
    let other = registry
        .attach(
            "other",
            1,
            || ServerConnection::new("probe", other_config.clone(), None, logger()),
            false,
        )
        .unwrap();
    let plain = registry
        .attach(
            "plain",
            1,
            || {
                ServerConnection::new(
                    "probe",
                    McpServerConfig {
                        enabled: Some(true),
                        ..Default::default()
                    },
                    None,
                    logger(),
                )
            },
            false,
        )
        .unwrap();
    assert_eq!(
        first.declaration_identity().as_deref(),
        Some(identity.as_str())
    );
    assert_ne!(
        other.declaration_identity().as_deref(),
        Some(identity.as_str())
    );
    assert_eq!(plain.declaration_identity(), None);
    registry.invalidate_identity(&identity).await.unwrap();
    assert_eq!(first.generation(), 1);
    assert_eq!(other.generation(), 0);
    assert_eq!(plain.generation(), 0);
    registry.dispose().await.unwrap();
}

/// An HTTP MCP fixture whose initialize opens a session. The session DELETE a client sends on close
/// stays unanswered until `release` is set, so each close waits out its own bounded DELETE.
async fn http_fixture() -> (
    String,
    tokio::sync::watch::Sender<bool>,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
    use serde_json::{Value, json};
    let (release, released) = tokio::sync::watch::channel(false);
    let app = Router::new().route(
        "/mcp",
        post(|Json(request): Json<Value>| async move {
            if request.get("id").is_none() {
                return StatusCode::ACCEPTED.into_response();
            }
            let method = request["method"].as_str().unwrap_or_default();
            // A legacy server does not know modern discovery: a generic JSON-RPC error selects the legacy era.
            if method == "server/discover" {
                return Json(json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32601,"message":"Method not found"}}))
                    .into_response();
            }
            let result = match method {
                "initialize" => json!({"protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"registry","version":"1"}}),
                _ => json!({}),
            };
            let reply = Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}));
            if method == "initialize" {
                return ([("mcp-session-id", "registry")], reply).into_response();
            }
            reply.into_response()
        })
        .delete(move || {
            let mut released = released.clone();
            async move {
                released
                    .wait_for(|released| *released)
                    .await
                    .expect("the test releases the session DELETE");
                StatusCode::OK
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                stopped.await.expect("stop signal");
            })
            .await
            .unwrap();
    });
    (format!("http://{address}/mcp"), release, stop, server)
}

fn connected_fixture(url: &str, name: &str, root: &std::path::Path) -> Arc<ServerConnection> {
    ServerConnection::new(
        name,
        McpServerConfig {
            enabled: Some(true),
            transport: Some(Transport::Http),
            url: Some(url.into()),
            auth: Some(Auth::Disabled(false)),
            connect_timeout_ms: Some(2000.0),
            ..Default::default()
        },
        None,
        Arc::new(Mutex::new(McpLogger::new(name, root, None).unwrap())),
    )
}

/// The (virtual) instant a connection is disabled, which its dispose does before it shuts the
/// transport down.
fn disabled_at(
    connection: &Arc<ServerConnection>,
) -> tokio::task::JoinHandle<tokio::time::Instant> {
    let mut states = connection.on_state_change();
    tokio::spawn(async move {
        loop {
            if states.recv().await.unwrap().state == ServerConnectionState::Disabled {
                return tokio::time::Instant::now();
            }
        }
    })
}

// host-registry.ts `dispose`: owned and shared connections close together (`Promise.all`), so a
// quit waits for one transport close, not one per group.
#[tokio::test]
async fn dispose_closes_owned_and_shared_connections_together() {
    use std::time::Duration;
    let (url, release, stop, server) = http_fixture().await;
    let root = tempfile::tempdir().unwrap();
    let registry = HostMcpRegistry::default();
    let owned = registry
        .attach(
            "owned",
            1,
            || connected_fixture(&url, "owned", root.path()),
            false,
        )
        .unwrap();
    let physical = connected_fixture(&url, "shared", root.path());
    let shared = maho_ext_mcp::shared_connection::SharedMcpConnection::with_idle_timeout(
        physical.clone(),
        root.path().into(),
        "hash".into(),
        Duration::from_secs(5),
        Duration::from_secs(60),
    );
    let lease = registry
        .attach_shared("shared", 1, || shared.clone())
        .unwrap();
    owned.connect().await.unwrap();
    lease.connect().await.unwrap();
    // Virtual time from here on: a process-less transport skips the shutdown grace
    // (lat-regress/mcp-close-grace), so only each close's unanswered session DELETE (400 ms) advances
    // the clock, and nothing does between the two disables when they start together.
    tokio::time::pause();
    let (owned_disabled, shared_disabled) = (disabled_at(&owned), disabled_at(&physical));
    let started = tokio::time::Instant::now();
    registry.dispose().await.unwrap();
    let elapsed = started.elapsed();
    let (owned_disabled, shared_disabled) = (
        owned_disabled.await.unwrap(),
        shared_disabled.await.unwrap(),
    );
    tokio::time::resume();
    let apart = owned_disabled.max(shared_disabled) - owned_disabled.min(shared_disabled);
    assert!(
        apart < Duration::from_millis(100),
        "one group waited for the other's transport close: {apart:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(400) && elapsed < Duration::from_millis(800),
        "dispose waited for {elapsed:?}, not one transport close"
    );
    assert_eq!(owned.state(), ServerConnectionState::Disabled);
    assert_eq!(physical.state(), ServerConnectionState::Disabled);
    release.send_replace(true);
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

/// senpi#9235: a released session's UI leaves the pooled connection; the remaining lease's takes over.
#[tokio::test]
async fn releasing_a_lease_withdraws_its_ui_from_the_pooled_connection() {
    use maho_ext_mcp::shared_connection::{SharedLeaseOptions, SharedMcpConnection};
    let root = tempfile::tempdir().unwrap();
    let registry = HostMcpRegistry::default();
    let ui = || -> Arc<dyn maho_ext_api::ExtensionUi> {
        Arc::new(crate::lifecycle_registration::TestUi)
    };
    let (first_ui, second_ui) = (ui(), ui());
    let options = |ui: &Arc<dyn maho_ext_api::ExtensionUi>| {
        Some(SharedLeaseOptions {
            elicitation_ui: Some(ui.clone()),
            ..Default::default()
        })
    };
    let first = registry
        .attach_shared_with_options("key", 1, options(&first_ui), || {
            SharedMcpConnection::with_idle_timeout(
                ServerConnection::new(
                    "server",
                    McpServerConfig::default(),
                    None,
                    Arc::new(Mutex::new(
                        McpLogger::new("server", root.path(), None).unwrap(),
                    )),
                ),
                root.path().into(),
                "hash".into(),
                std::time::Duration::from_secs(60),
                std::time::Duration::from_secs(600),
            )
        })
        .unwrap();
    let second = registry
        .attach_shared_with_options("key", 2, options(&second_ui), || {
            panic!("shared entry should avoid factory")
        })
        .unwrap();
    let connection = first.base_connection();
    connection.set_elicitation_ui(Some(second_ui.clone()));

    second.dispose();

    let held = connection
        .elicitation_ui()
        .expect("the remaining lease's UI");
    assert!(Arc::ptr_eq(&held, &first_ui));
    assert_eq!(Arc::strong_count(&second_ui), 1);
    drop(held);
    first.dispose();
    assert!(connection.elicitation_ui().is_none());
    assert_eq!(Arc::strong_count(&first_ui), 1);
}
