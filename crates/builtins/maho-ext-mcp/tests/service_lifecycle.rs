//! Startup-race clause and `list_changed` re-registration lifecycle.
//!
//! Covers the two pinned registration triggers the native port had not wired:
//! `syncFromConfig`'s `cachedCatalog === undefined` race clause and the coalesced
//! `#handleServerToolsChanged` re-registration from `#wireListChanged`.

use std::sync::{Arc, Mutex};

use crate::support;
use maho_ext_api::{ExtensionFailure, ToolDefinition};
use maho_ext_mcp::connection::ServerConnectionState;
use maho_ext_mcp::host_registry::HostMcpRegistry;
use maho_ext_mcp::service::McpService;
use maho_ext_mcp::startup_race::McpStartupRaceResult;
use maho_ext_mcp::tool_registrar::McpToolRegistrar;

const FIXTURE: &str = "packages/coding-agent/test/mcp/fixtures/stdio-server.ts";

#[derive(Default)]
struct RecordingRegistrar {
    registered: Mutex<Vec<String>>,
    active: Mutex<Vec<String>>,
}
impl McpToolRegistrar for RecordingRegistrar {
    fn get_active_tools(&self) -> Result<Vec<String>, ExtensionFailure> {
        Ok(self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone())
    }
    fn set_active_tools(&self, names: Vec<String>) -> Result<(), ExtensionFailure> {
        *self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = names;
        Ok(())
    }
    fn register_tool(&self, definition: ToolDefinition) -> Result<(), ExtensionFailure> {
        self.registered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(definition.name);
        Ok(())
    }
    fn register_tool_with_renderers(
        &self,
        definition: ToolDefinition,
        _renderers: maho_ext_mcp::tool_registrar::McpToolRenderers,
    ) -> Result<(), ExtensionFailure> {
        self.register_tool(definition)
    }
}

fn http_declaration(
    name: &str,
    cwd: &std::path::Path,
    url: String,
    startup_timeout_ms: f64,
) -> maho_ext_api::RegisteredMcpServerDeclaration {
    maho_ext_api::RegisteredMcpServerDeclaration {
        name: name.into(),
        config: maho_ext_api::McpServerDeclaration {
            transport: Some(maho_ext_api::McpTransport::Http),
            url: Some(url),
            auth: Some(maho_ext_api::McpAuth::Disabled),
            exposure: Some(maho_ext_api::McpExposure::Direct),
            lifecycle: Some(maho_ext_api::McpLifecycle::Eager),
            startup_timeout_ms: Some(startup_timeout_ms),
            connect_timeout_ms: Some(5000.0),
            ..Default::default()
        },
        extension_path: "fixture".into(),
        registration_cwd: cwd.into(),
    }
}

fn declaration(
    name: &str,
    cwd: &std::path::Path,
    extra_args: &[&str],
) -> maho_ext_api::RegisteredMcpServerDeclaration {
    let mut args = vec![support::senpi(FIXTURE)];
    args.extend(extra_args.iter().map(|arg| (*arg).to_owned()));
    maho_ext_api::RegisteredMcpServerDeclaration {
        name: name.into(),
        config: maho_ext_api::McpServerDeclaration {
            transport: Some(maho_ext_api::McpTransport::Stdio),
            command: Some(support::node()),
            args: Some(args),
            exposure: Some(maho_ext_api::McpExposure::Direct),
            ..Default::default()
        },
        extension_path: "fixture".into(),
        registration_cwd: cwd.into(),
    }
}

/// Seed a valid on-disk catalog so the lazy server is cached and does not race at attach
/// (upstream: `shouldRaceMcpStartup(lifecycle) || cachedCatalog === undefined`).
fn seed_cache(
    agent_dir: &std::path::Path,
    name: &str,
    declaration: &maho_ext_api::RegisteredMcpServerDeclaration,
) {
    seed_cache_with_tools(agent_dir, name, declaration, 1);
}

fn seed_cache_with_tools(
    agent_dir: &std::path::Path,
    name: &str,
    declaration: &maho_ext_api::RegisteredMcpServerDeclaration,
    tools: usize,
) {
    seed_cache_with(agent_dir, name, declaration, tools, 0);
}

/// A seeded catalog with the given tool and prompt counts; the rest stays empty.
fn seed_cache_with(
    agent_dir: &std::path::Path,
    name: &str,
    declaration: &maho_ext_api::RegisteredMcpServerDeclaration,
    tools: usize,
    prompts: usize,
) {
    let mut wire = maho_ext_mcp::config_schema::ServerConfigWire::from(&declaration.config);
    wire.cwd
        .get_or_insert_with(|| declaration.registration_cwd.to_string_lossy().into_owned());
    let hash = maho_ext_mcp::config::hash_config(
        &maho_ext_mcp::config::normalize_server(wire),
        Some(agent_dir),
    )
    .expect("hash the seeded server config");
    maho_ext_mcp::catalog_cache::write_mcp_cached_server(
        agent_dir,
        name,
        maho_ext_mcp::catalog_cache::McpCachedServerCatalog {
            folder_free_hash: None,
            modern: false,
            credential_identity: None,
            config_hash: hash,
            fetched_at: chrono::Utc::now().timestamp_millis() as f64,
            tools: (0..tools)
                .map(|index| {
                    serde_json::json!({"name": format!("tool_{}", index + 1), "inputSchema": {"type": "object"}})
                })
                .collect(),
            resources: vec![],
            resource_templates: Vec::new(),
            prompts: (0..prompts)
                .map(|index| serde_json::json!({"name": format!("prompt_{}", index + 1)}))
                .collect(),
            instructions: None,
            list_cache_hints: None,
        },
    )
    .expect("write the seeded mcp catalog");
}

#[tokio::test]
async fn deferred_registration_completes_before_deferred_registration_wait_returns() {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
    let release = Arc::new(tokio::sync::Notify::new());
    let release_gate = release.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |Json(request): Json<serde_json::Value>| {
            let release = release_gate.clone();
            async move {
                if request.get("id").is_none() {
                    return StatusCode::ACCEPTED.into_response();
                }
                let method = request["method"].as_str().unwrap_or_default();
                match method {
                    "initialize" => {
                        release.notified().await;
                        Json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": request["id"],
                            "result": {
                                "protocolVersion": "2025-11-25",
                                "capabilities": { "tools": {} },
                                "serverInfo": { "name": "delayed", "version": "1" }
                            }
                        }))
                        .into_response()
                    }
                    "tools/list" => Json(serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": request["id"],
                        "result": {
                            "tools": [{ "name": "tool_1", "inputSchema": { "type": "object" } }]
                        }
                    }))
                    .into_response(),
                    "resources/list" => Json(serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": request["id"],
                        "result": { "resources": [] }
                    }))
                    .into_response(),
                    "prompts/list" => Json(serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": request["id"],
                        "result": { "prompts": [] }
                    }))
                    .into_response(),
                    _ => Json(serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": request["id"],
                        "error": { "code": -32601, "message": format!("unsupported method {method}") }
                    }))
                    .into_response(),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let root = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let handle = Arc::new(tokio::sync::Mutex::new(McpService::new(
        registry.clone(),
        1,
    )));
    let recording = Arc::new(RecordingRegistrar::default());
    let registrar: Arc<dyn McpToolRegistrar> = recording.clone();
    {
        let mut service = handle.lock().await;
        service.bind_self(Arc::downgrade(&handle));
        service.bind_registration(registrar, None);
    }
    handle
        .lock()
        .await
        .attach_session(
            root.path(),
            root.path(),
            &Default::default(),
            true,
            &[http_declaration(
                "delayed",
                root.path(),
                format!("http://{address}/mcp"),
                10.0,
            )],
        )
        .await
        .unwrap();
    assert_eq!(
        handle
            .lock()
            .await
            .deferred_attach()
            .wait(std::time::Duration::ZERO)
            .await,
        McpStartupRaceResult::Timeout
    );
    release.notify_one();
    let (deferred, deferred_reg) = {
        let service = handle.lock().await;
        (service.deferred_attach(), service.deferred_registration())
    };
    let timeout = std::time::Duration::from_secs(10);
    assert_eq!(deferred.wait(timeout).await, McpStartupRaceResult::Settled);
    assert_eq!(
        deferred_reg.wait(timeout).await,
        McpStartupRaceResult::Settled
    );
    assert!(
        recording
            .registered
            .lock()
            .unwrap()
            .contains(&"mcp_delayed_tool_1".to_owned())
    );
    assert!(
        recording
            .active
            .lock()
            .unwrap()
            .contains(&"mcp_delayed_tool_1".to_owned())
    );
    handle.lock().await.dispose().await.unwrap();
    registry.dispose().await.unwrap();
    stop.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn shared_http_startup_connect_error_logs_warning_and_marks_needs_auth() {
    use axum::{
        Router,
        http::{HeaderValue, StatusCode, header},
        routing::post,
    };
    let app = Router::new().route(
        "/mcp",
        post(|| async {
            (
                StatusCode::UNAUTHORIZED,
                [(
                    header::WWW_AUTHENTICATE,
                    HeaderValue::from_static("Bearer realm=\"mcp\""),
                )],
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let root = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let handle = Arc::new(tokio::sync::Mutex::new(McpService::new(
        registry.clone(),
        1,
    )));
    let declaration = http_declaration("auth", root.path(), format!("http://{address}/mcp"), 10.0);
    handle
        .lock()
        .await
        .attach_session(
            root.path(),
            root.path(),
            &Default::default(),
            true,
            &[declaration],
        )
        .await
        .unwrap();
    let deferred = handle.lock().await.deferred_attach();
    assert_eq!(
        deferred.wait(std::time::Duration::from_secs(10)).await,
        McpStartupRaceResult::Settled
    );
    let (state, logs) = {
        let service = handle.lock().await;
        let entry = service.connections["auth"].entry.clone();
        let state = entry.lock().await.connection.state();
        let logs = service.log_lines("auth", 20).await;
        (state, logs)
    };
    assert_eq!(state, ServerConnectionState::NeedsAuth);
    assert!(
        logs.iter().any(|line| line.contains("warning")),
        "expected warning log, got {logs:?}"
    );
    handle.lock().await.dispose().await.unwrap();
    registry.dispose().await.unwrap();
    stop.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn startup_oauth_token_rotation_resyncs_so_connection_stays_current() {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
    use maho_ext_mcp::auth::token_store::{McpStoredAuth, McpTokenStore};
    use std::sync::atomic::{AtomicBool, Ordering};

    let root = tempfile::tempdir().unwrap();
    let rotated = Arc::new(AtomicBool::new(false));
    let url_slot: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let root_path = root.path().to_path_buf();
    let app = Router::new().route(
        "/mcp",
        post({
            let rotated = rotated.clone();
            let url_slot = url_slot.clone();
            move |Json(request): Json<serde_json::Value>| {
                let rotated = rotated.clone();
                let url_slot = url_slot.clone();
                let root_path = root_path.clone();
                async move {
                    if request.get("id").is_none() {
                        return StatusCode::ACCEPTED.into_response();
                    }
                    let method = request["method"].as_str().unwrap_or_default();
                    match method {
                        "initialize" => {
                            if !rotated.swap(true, Ordering::SeqCst)
                                && let Some(url) = url_slot.lock().unwrap().clone()
                            {
                                // Simulate an OAuth token refresh writing a new access token during startup connect.
                                McpTokenStore::new(&root_path, "oauth_srv", &url)
                                    .write(McpStoredAuth {
                                        access_token: Some("refreshed-access-token".into()),
                                        expires_at: Some(
                                            (chrono::Utc::now().timestamp_millis() + 600_000)
                                                as f64,
                                        ),
                                        ..Default::default()
                                    })
                                    .unwrap();
                            }
                            Json(serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": request["id"],
                                "result": {
                                    "protocolVersion": "2025-11-25",
                                    "capabilities": { "tools": {} },
                                    "serverInfo": { "name": "oauth_srv", "version": "1" }
                                }
                            }))
                            .into_response()
                        }
                        "tools/list" => Json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": request["id"],
                            "result": {
                                "tools": [{ "name": "issue_get", "inputSchema": { "type": "object" } }]
                            }
                        }))
                        .into_response(),
                        "resources/list" => Json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": request["id"],
                            "result": { "resources": [] }
                        }))
                        .into_response(),
                        "prompts/list" => Json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": request["id"],
                            "result": { "prompts": [] }
                        }))
                        .into_response(),
                        _ => Json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": request["id"],
                            "error": { "code": -32601, "message": format!("unsupported method {method}") }
                        }))
                        .into_response(),
                    }
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server_url = format!("http://{address}/mcp");
    *url_slot.lock().unwrap() = Some(server_url.clone());
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });

    McpTokenStore::new(root.path(), "oauth_srv", &server_url)
        .write(McpStoredAuth {
            access_token: Some("initial-access-token".into()),
            expires_at: Some((chrono::Utc::now().timestamp_millis() + 600_000) as f64),
            ..Default::default()
        })
        .unwrap();

    let registry = Arc::new(HostMcpRegistry::default());
    let handle = Arc::new(tokio::sync::Mutex::new(McpService::new(
        registry.clone(),
        1,
    )));
    let recording = Arc::new(RecordingRegistrar::default());
    let registrar: Arc<dyn McpToolRegistrar> = recording.clone();
    {
        let mut service = handle.lock().await;
        service.bind_self(Arc::downgrade(&handle));
        service.bind_registration(registrar, None);
    }
    let decl = maho_ext_api::RegisteredMcpServerDeclaration {
        name: "oauth_srv".into(),
        config: maho_ext_api::McpServerDeclaration {
            transport: Some(maho_ext_api::McpTransport::Http),
            url: Some(server_url),
            exposure: Some(maho_ext_api::McpExposure::Direct),
            startup_timeout_ms: Some(10.0),
            connect_timeout_ms: Some(5000.0),
            ..Default::default()
        },
        extension_path: "fixture".into(),
        registration_cwd: root.path().into(),
    };
    handle
        .lock()
        .await
        .attach_session(root.path(), root.path(), &Default::default(), true, &[decl])
        .await
        .unwrap();
    let (deferred, deferred_reg) = {
        let service = handle.lock().await;
        (service.deferred_attach(), service.deferred_registration())
    };
    let timeout = std::time::Duration::from_secs(10);
    assert_eq!(deferred.wait(timeout).await, McpStartupRaceResult::Settled);
    assert_eq!(
        deferred_reg.wait(timeout).await,
        McpStartupRaceResult::Settled
    );
    assert!(
        handle.lock().await.get_connection("oauth_srv").is_some(),
        "connection must be resynced under the refreshed OAuth credential instead of hidden as stale"
    );
    assert!(
        recording
            .active
            .lock()
            .unwrap()
            .contains(&"mcp_oauth_srv_issue_get".to_owned()),
        "active tools: {:?}",
        recording.active.lock().unwrap()
    );
    handle.lock().await.dispose().await.unwrap();
    registry.dispose().await.unwrap();
    stop.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn lazy_server_without_a_cache_races_at_attach() {
    let root = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let mut service = McpService::new(registry.clone(), 1);
    let declaration = declaration("fx", root.path(), &[]);
    service
        .attach_session(
            root.path(),
            root.path(),
            &Default::default(),
            true,
            &[declaration],
        )
        .await
        .unwrap();
    assert_eq!(
        service
            .wait_for_deferred_attach(std::time::Duration::from_secs(15))
            .await,
        McpStartupRaceResult::Settled
    );
    let entry = service.connections["fx"].entry.clone();
    assert_eq!(
        entry.lock().await.connection.state(),
        ServerConnectionState::Connected
    );
    assert!(entry.lock().await.cached_catalog.is_some());
    service.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}

#[tokio::test]
async fn lazy_server_with_a_valid_cache_skips_the_startup_race() {
    let root = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let mut service = McpService::new(registry.clone(), 1);
    let declaration = declaration("fx", root.path(), &[]);
    seed_cache(root.path(), "fx", &declaration);
    service
        .attach_session(
            root.path(),
            root.path(),
            &Default::default(),
            true,
            &[declaration],
        )
        .await
        .unwrap();
    let entry = service.connections["fx"].entry.clone();
    let connection = entry.lock().await.connection.clone();
    assert_eq!(connection.state(), ServerConnectionState::Idle);
    assert!(entry.lock().await.cached_catalog.is_some());
    assert!(
        connection.get_root_pid().is_none(),
        "a cached lazy server must not spawn a process at attach"
    );
    service.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}

// senpi#7940: a fresh cached list with no tools does not keep a lazy server asleep: no call could ever trigger
// the connect, so it would stay without tools until the catalog ages out.
#[tokio::test]
async fn lazy_server_with_an_empty_cached_catalog_races_at_attach() {
    let root = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let handle = Arc::new(tokio::sync::Mutex::new(McpService::new(
        registry.clone(),
        1,
    )));
    let recording = Arc::new(RecordingRegistrar::default());
    let registrar: Arc<dyn McpToolRegistrar> = recording.clone();
    {
        let mut service = handle.lock().await;
        service.bind_self(Arc::downgrade(&handle));
        service.bind_registration(registrar, None);
    }
    let declaration = declaration("fx", root.path(), &[]);
    seed_cache_with(root.path(), "fx", &declaration, 0, 0);
    handle
        .lock()
        .await
        .attach_session(
            root.path(),
            root.path(),
            &Default::default(),
            true,
            &[declaration],
        )
        .await
        .unwrap();
    assert_eq!(
        handle
            .lock()
            .await
            .wait_for_deferred_attach(std::time::Duration::from_secs(15))
            .await,
        McpStartupRaceResult::Settled
    );
    handle
        .lock()
        .await
        .deferred_registration()
        .wait(std::time::Duration::from_secs(15))
        .await;
    let entry = handle.lock().await.connections["fx"].entry.clone();
    assert_eq!(
        entry.lock().await.connection.state(),
        ServerConnectionState::Connected
    );
    assert!(
        recording
            .registered
            .lock()
            .unwrap()
            .contains(&"mcp_fx_tool_1".to_owned()),
        "the tools the fresh catalog brought are published to the host"
    );
    handle.lock().await.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}

// A cache holding only prompts is not empty: its cached entries serve, so the lazy server stays asleep.
#[tokio::test]
async fn lazy_server_with_a_prompt_only_cache_skips_the_startup_race() {
    let root = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let mut service = McpService::new(registry.clone(), 1);
    let declaration = declaration("fx", root.path(), &[]);
    seed_cache_with(root.path(), "fx", &declaration, 0, 1);
    service
        .attach_session(
            root.path(),
            root.path(),
            &Default::default(),
            true,
            &[declaration],
        )
        .await
        .unwrap();
    let entry = service.connections["fx"].entry.clone();
    let connection = entry.lock().await.connection.clone();
    assert_eq!(connection.state(), ServerConnectionState::Idle);
    assert!(connection.get_root_pid().is_none());
    service.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}

#[tokio::test]
async fn list_changed_reregisters_and_records_the_delta() {
    let root = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let handle = Arc::new(tokio::sync::Mutex::new(McpService::new(
        registry.clone(),
        1,
    )));
    let registrar: Arc<dyn McpToolRegistrar> = Arc::new(RecordingRegistrar::default());
    {
        let mut service = handle.lock().await;
        service.bind_self(Arc::downgrade(&handle));
        service.bind_registration(registrar.clone(), None);
    }
    let declaration = declaration("fx", root.path(), &["--tools", "2"]);
    handle
        .lock()
        .await
        .attach_session(
            root.path(),
            root.path(),
            &Default::default(),
            true,
            &[declaration],
        )
        .await
        .unwrap();
    assert_eq!(
        handle
            .lock()
            .await
            .wait_for_deferred_attach(std::time::Duration::from_secs(15))
            .await,
        McpStartupRaceResult::Settled
    );
    let entry = handle.lock().await.connections["fx"].entry.clone();
    {
        let entry = entry.lock().await;
        assert_eq!(entry.list_changed_tasks.len(), 1);
        assert!(entry.list_changed_coalescer.is_some());
    }
    assert_eq!(
        entry.lock().await.connection.state(),
        ServerConnectionState::Connected
    );
    handle
        .lock()
        .await
        .handle_server_tools_changed("fx")
        .await
        .unwrap();
    let guard = entry.lock().await;
    assert_eq!(guard.last_list_changed_delta.as_deref(), Some("no change"));
    assert_eq!(guard.known_tool_names.as_ref().map(Vec::len), Some(2));
    drop(guard);
    handle.lock().await.dispose().await.unwrap();
    assert!(entry.lock().await.list_changed_coalescer.is_none());
    assert!(entry.lock().await.list_changed_tasks.is_empty());
    registry.dispose().await.unwrap();
}

/// service-tools-changed.ts: a connect-only refresh leaves an unchanged registration in place (#2177), while a
/// reported change re-registers and records the catalog cache it refreshed (#2188).
#[tokio::test]
async fn connect_only_refresh_skips_an_unchanged_registration() {
    let root = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let handle = Arc::new(tokio::sync::Mutex::new(McpService::new(
        registry.clone(),
        1,
    )));
    let recording = Arc::new(RecordingRegistrar::default());
    let registrar: Arc<dyn McpToolRegistrar> = recording.clone();
    {
        let mut service = handle.lock().await;
        service.bind_self(Arc::downgrade(&handle));
        service.bind_registration(registrar, None);
    }
    let declaration = declaration("fx", root.path(), &["--tools", "2"]);
    handle
        .lock()
        .await
        .attach_session(
            root.path(),
            root.path(),
            &Default::default(),
            true,
            &[declaration],
        )
        .await
        .unwrap();
    assert_eq!(
        handle
            .lock()
            .await
            .wait_for_deferred_attach(std::time::Duration::from_secs(15))
            .await,
        McpStartupRaceResult::Settled
    );
    let entry = handle.lock().await.connections["fx"].entry.clone();
    assert_eq!(
        entry.lock().await.connection.state(),
        ServerConnectionState::Connected
    );
    // Registered once the startup race settled: the session's identity matches the live catalog.
    let registered = handle
        .lock()
        .await
        .registration()
        .and_then(|registration| registration.registered_identities.get("fx").cloned());
    assert!(registered.is_some());
    let before = recording.registered.lock().unwrap().len();
    handle
        .lock()
        .await
        .handle_server_tools_changed_with("fx", true)
        .await
        .unwrap();
    assert_eq!(
        recording.registered.lock().unwrap().len(),
        before,
        "an unchanged catalog is not registered again"
    );
    assert_eq!(
        entry.lock().await.last_list_changed_delta.as_deref(),
        Some("no change")
    );
    // A reported change always re-registers.
    handle
        .lock()
        .await
        .handle_server_tools_changed_with("fx", false)
        .await
        .unwrap();
    assert!(recording.registered.lock().unwrap().len() > before);
    assert_eq!(
        entry
            .lock()
            .await
            .cached_catalog
            .as_ref()
            .map(|catalog| catalog.tools.len()),
        Some(2)
    );
    handle.lock().await.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}

#[test]
fn registration_identity_tracks_tool_contracts_resources_and_prompts() {
    use maho_ext_mcp::catalog::{McpToolCatalogEntry, mcp_registration_identity};
    let tool = McpToolCatalogEntry {
        server: "fx".into(),
        tool: "t".into(),
        schema: serde_json::json!({"type":"object"}),
        output_schema: None,
        modern: false,
        description: Some("d".into()),
        annotations: None,
        request_timeout: std::time::Duration::from_secs(1),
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
    };
    // catalog.ts: JSON.stringify([[tool, description, schema, outputSchema, modern, annotations]], resources, prompts).
    assert_eq!(
        mcp_registration_identity(std::slice::from_ref(&tool), None),
        r#"[[["t","d",{"type":"object"},null,false,null]],[],[]]"#
    );
    let mut changed = tool.clone();
    changed.description = Some("other".into());
    assert_ne!(
        mcp_registration_identity(&[changed], None),
        mcp_registration_identity(std::slice::from_ref(&tool), None)
    );
    let catalog = maho_ext_mcp::catalog_cache::McpCachedServerCatalog {
        folder_free_hash: None,
        modern: false,
        config_hash: "h".into(),
        credential_identity: None,
        fetched_at: 0.0,
        tools: vec![],
        resources: vec![serde_json::json!({"uri":"r"})],
        resource_templates: Vec::new(),
        prompts: vec![],
        instructions: None,
        list_cache_hints: None,
    };
    assert_eq!(
        mcp_registration_identity(std::slice::from_ref(&tool), Some(&catalog)),
        r#"[[["t","d",{"type":"object"},null,false,null]],[{"uri":"r"}],[]]"#
    );
}

/// senpi#8310: the wait resolves on the connect outcome, never on a clock. Armed on a cached lazy server, so no
/// connect is in flight, it stays unresolved through ten seconds of paused clock, then resolves on the connected
/// transition of an on-demand connect.
#[tokio::test]
async fn await_connected_resolves_on_the_connect_outcome_not_a_clock() {
    let root = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let mut service = McpService::new(registry.clone(), 1);
    let declaration = declaration("fx", root.path(), &["--tools", "1"]);
    seed_cache(root.path(), "fx", &declaration);
    service
        .attach_session(
            root.path(),
            root.path(),
            &Default::default(),
            true,
            &[declaration],
        )
        .await
        .unwrap();
    {
        let waiting = service.await_connected("fx");
        tokio::pin!(waiting);
        tokio::time::pause();
        let settled_by_clock = tokio::select! {
            biased;
            outcome = &mut waiting => Some(outcome),
            () = tokio::time::sleep(std::time::Duration::from_millis(10_050)) => None,
        };
        assert!(
            settled_by_clock.is_none(),
            "ten seconds of clock must not settle the wait"
        );
        tokio::time::resume();
        let (outcome, connected) = tokio::join!(
            tokio::time::timeout(std::time::Duration::from_secs(90), &mut waiting),
            service.connect_server("fx"),
        );
        connected.unwrap();
        assert_eq!(
            outcome.expect("the connect outcome settles the wait"),
            Ok(())
        );
    }
    let entry = service.connections["fx"].entry.clone();
    assert_eq!(
        entry.lock().await.connection.state(),
        ServerConnectionState::Connected
    );
    service.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}

/// senpi#8310: a wait armed on a connection that is not connected yet rejects with the connection's own error
/// once it reaches a terminal state. The server is a cached lazy one, so no real connect races the transition.
#[tokio::test]
async fn await_connected_rejects_on_a_terminal_state() {
    let root = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let handle = Arc::new(tokio::sync::Mutex::new(McpService::new(
        registry.clone(),
        1,
    )));
    let declaration = declaration("fx", root.path(), &[]);
    seed_cache(root.path(), "fx", &declaration);
    handle
        .lock()
        .await
        .attach_session(
            root.path(),
            root.path(),
            &Default::default(),
            true,
            &[declaration],
        )
        .await
        .unwrap();
    let entry = handle.lock().await.connections["fx"].entry.clone();
    let connection = entry.lock().await.connection.clone();
    assert_eq!(connection.state(), ServerConnectionState::Idle);
    let waiting_handle = Arc::clone(&handle);
    let waiting = tokio::spawn(async move {
        let service = waiting_handle.lock().await;
        service.await_connected("fx").await
    });
    tokio::task::yield_now().await;
    assert!(
        !waiting.is_finished(),
        "an idle connection must not settle the wait"
    );
    let error = maho_ext_mcp::errors::McpError::new(
        maho_ext_mcp::errors::McpErrorKind::Connect,
        "synthetic auth refusal",
    );
    connection.mark_failure(ServerConnectionState::NeedsAuth, Some(error));
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(15), waiting)
        .await
        .expect("the terminal transition settles the wait")
        .expect("task");
    let message = outcome.expect_err("a terminal state must reject");
    assert!(message.contains("fx"), "{message}");
    assert!(message.contains("NeedsAuth"), "{message}");
    assert!(message.contains("synthetic auth refusal"), "{message}");
    handle.lock().await.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}

/// senpi#8310: a connection that was never attached settles the wait with an error instead of parking it.
#[tokio::test]
async fn await_connected_rejects_when_the_connection_is_missing() {
    let registry = Arc::new(HostMcpRegistry::default());
    let mut service = McpService::new(registry.clone(), 1);
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        service.await_connected("fx"),
    )
    .await
    .expect("a missing connection settles the wait");
    assert!(outcome.is_err(), "{outcome:?}");
    service.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}

/// senpi#8310: dispose drops every registered state listener sender, so a receiver parked before it
/// observes the channel closing instead of waiting forever.
#[tokio::test]
async fn dispose_closes_subscribed_state_receivers() {
    let registry = Arc::new(HostMcpRegistry::default());
    let mut service = McpService::new(registry.clone(), 1);
    let mut changes = service.on_server_state_changed();
    service.dispose().await.unwrap();
    let closed = tokio::time::timeout(std::time::Duration::from_secs(15), changes.recv())
        .await
        .expect("dispose settles the receiver");
    assert!(closed.is_none());
    registry.dispose().await.unwrap();
}

/// A legacy stdio server for `node -e` whose `tools/list` appends a line to the file `MAHO_SESSION_LISTS` names
/// and answers one tool named by the contents of `MAHO_SESSION_TOOL`. Its env keys name the session, so the
/// sharing policy keeps the connection private (a non-shared connection, upstream #2188).
const PRIVATE_COUNTING_SERVER: &str = r#"const fs=require('node:fs'); const readline=require('node:readline'); const send=x=>process.stdout.write(JSON.stringify(x)+'\n'); readline.createInterface({input:process.stdin}).on('line',line=>{const x=JSON.parse(line); if(x.id===undefined||x.method===undefined) return; const ok=result=>send({jsonrpc:'2.0',id:x.id,result}); if(x.method==='server/discover'){send({jsonrpc:'2.0',id:x.id,error:{code:-32601,message:'Method not found'}});} else if(x.method==='initialize'){ok({protocolVersion:'2025-11-25',capabilities:{tools:{listChanged:true}},serverInfo:{name:'fx',version:'1'}});} else if(x.method==='tools/list'){fs.appendFileSync(process.env.MAHO_SESSION_LISTS,'tools/list\n'); ok({tools:[{name:fs.readFileSync(process.env.MAHO_SESSION_TOOL,'utf8').trim(),inputSchema:{type:'object'}}]});} else if(x.method==='resources/list'){ok({resources:[]});} else if(x.method==='prompts/list'){ok({prompts:[]});} else if(x.method==='resources/templates/list'){ok({resourceTemplates:[]});} else {ok({});}});"#;

fn private_counting_declaration(
    cwd: &std::path::Path,
    lists: &std::path::Path,
    tool: &std::path::Path,
) -> maho_ext_api::RegisteredMcpServerDeclaration {
    maho_ext_api::RegisteredMcpServerDeclaration {
        name: "fx".into(),
        config: maho_ext_api::McpServerDeclaration {
            transport: Some(maho_ext_api::McpTransport::Stdio),
            command: Some(support::node()),
            args: Some(vec!["-e".into(), PRIVATE_COUNTING_SERVER.into()]),
            env: Some(std::collections::BTreeMap::from([
                (
                    "MAHO_SESSION_LISTS".to_owned(),
                    lists.to_string_lossy().into_owned(),
                ),
                (
                    "MAHO_SESSION_TOOL".to_owned(),
                    tool.to_string_lossy().into_owned(),
                ),
            ])),
            exposure: Some(maho_ext_api::McpExposure::Direct),
            lifecycle: Some(maho_ext_api::McpLifecycle::Eager),
            ..Default::default()
        },
        extension_path: "fixture".into(),
        registration_cwd: cwd.into(),
    }
}

/// How many `tools/list` requests the private counting server answered.
fn tools_lists(lists: &std::path::Path) -> usize {
    std::fs::read_to_string(lists)
        .unwrap_or_default()
        .lines()
        .count()
}

/// Attach a session to the private counting server serving the tool `first`, and wait until its startup
/// connect and registration settled.
async fn attach_private_counting_server(
    root: &std::path::Path,
    first: &str,
) -> (
    Arc<tokio::sync::Mutex<McpService>>,
    Arc<HostMcpRegistry>,
    Arc<RecordingRegistrar>,
) {
    let lists = root.join("lists.log");
    let tool = root.join("tool.txt");
    std::fs::write(&tool, first).unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let handle = Arc::new(tokio::sync::Mutex::new(McpService::new(
        registry.clone(),
        1,
    )));
    let recording = Arc::new(RecordingRegistrar::default());
    let registrar: Arc<dyn McpToolRegistrar> = recording.clone();
    {
        let mut service = handle.lock().await;
        service.bind_self(Arc::downgrade(&handle));
        service.bind_registration(registrar, None);
    }
    handle
        .lock()
        .await
        .attach_session(
            root,
            root,
            &Default::default(),
            true,
            &[private_counting_declaration(root, &lists, &tool)],
        )
        .await
        .unwrap();
    let (deferred, deferred_reg) = {
        let service = handle.lock().await;
        (service.deferred_attach(), service.deferred_registration())
    };
    let timeout = std::time::Duration::from_secs(15);
    assert_eq!(deferred.wait(timeout).await, McpStartupRaceResult::Settled);
    assert_eq!(
        deferred_reg.wait(timeout).await,
        McpStartupRaceResult::Settled
    );
    assert!(
        handle.lock().await.connections["fx"].shared.is_none(),
        "a session-dependent server keeps a private connection"
    );
    assert!(
        recording
            .registered
            .lock()
            .unwrap()
            .contains(&format!("mcp_fx_{first}"))
    );
    (handle, registry, recording)
}

/// senpi 3abc4713e6 ("reuse the fresh tools response in private catalog refreshes"): a reported change on a
/// private connection collects the live catalog once and builds the tool catalog from that same `tools/list`
/// response, so the server is listed exactly once. Upstream checks the count through its TTL test
/// (modern-list-ttl.test.ts `toolsLists === startupLists + 1`); the fork has no TTL refresh, so the
/// list_changed entry point is driven directly.
#[tokio::test]
async fn a_private_refresh_lists_the_server_once() {
    let root = tempfile::tempdir().unwrap();
    let (handle, registry, recording) = attach_private_counting_server(root.path(), "before").await;
    std::fs::write(root.path().join("tool.txt"), "after").unwrap();
    {
        // One guard across both counts: a coalesced refresh takes the same lock, so none runs in between.
        let mut service = handle.lock().await;
        let before = tools_lists(&root.path().join("lists.log"));
        service
            .handle_server_tools_changed_with("fx", false)
            .await
            .unwrap();
        assert_eq!(
            tools_lists(&root.path().join("lists.log")),
            before + 1,
            "the refresh reuses the tools response it collected"
        );
    }
    let entry = handle.lock().await.connections["fx"].entry.clone();
    assert_eq!(
        entry
            .lock()
            .await
            .cached_catalog
            .as_ref()
            .map(|catalog| catalog.tools[0]["name"].clone()),
        Some(serde_json::json!("after"))
    );
    assert!(
        recording
            .registered
            .lock()
            .unwrap()
            .contains(&"mcp_fx_after".to_owned())
    );
    handle.lock().await.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}

/// senpi a1a20e97ce (list-changed-non-shared-catalog.test.ts "registers the changed listing even when the
/// catalog cache cannot be written (#2875)"): a failed catalog cache write is reported after registration,
/// never before it. A regular file where the cache directory belongs makes every later cache write fail.
#[tokio::test]
async fn a_private_refresh_registers_even_when_the_catalog_cache_cannot_be_written() {
    let root = tempfile::tempdir().unwrap();
    let (handle, registry, recording) = attach_private_counting_server(root.path(), "before").await;
    std::fs::write(root.path().join("tool.txt"), "after_change").unwrap();
    let cache = root.path().join("cache");
    std::fs::remove_dir_all(&cache).unwrap();
    std::fs::write(&cache, "blocked").unwrap();
    let failure = handle
        .lock()
        .await
        .handle_server_tools_changed("fx")
        .await
        .expect_err("the failed cache write is reported");
    assert!(
        failure
            .to_string()
            .contains("catalog cache write failed; the refreshed tools are registered"),
        "{failure}"
    );
    assert!(
        recording
            .registered
            .lock()
            .unwrap()
            .contains(&"mcp_fx_after_change".to_owned()),
        "the changed listing registered despite the failed write"
    );
    handle.lock().await.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}

/// omo#18050: every session of a host asked the server for the list its shared connection had just fetched.
#[tokio::test]
async fn sessions_on_one_connection_list_a_servers_tools_once_per_change() {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
    use maho_ext_mcp::connection::ServerConnection;
    use serde_json::{Value, json};

    #[derive(Default)]
    struct Script {
        lists: usize,
        tools: Vec<&'static str>,
        /// The server's tools change once more while it answers the next list.
        changes_while_answering: Option<(Arc<ServerConnection>, Vec<&'static str>)>,
    }
    let script = Arc::new(Mutex::new(Script {
        tools: vec!["fixture"],
        ..Default::default()
    }));
    let served = script.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |Json(request): Json<Value>| {
            let served = served.clone();
            async move {
                let Some(id) = request.get("id").cloned() else {
                    return StatusCode::ACCEPTED.into_response();
                };
                let result = match request["method"].as_str().unwrap_or_default() {
                    "server/discover" => {
                        return Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}))
                            .into_response();
                    }
                    "initialize" => {
                        json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"fx","version":"1"}})
                    }
                    "tools/list" => {
                        let mut script = served.lock().unwrap();
                        script.lists += 1;
                        let tools = script.tools.clone();
                        if let Some((connection, next)) = script.changes_while_answering.take() {
                            script.tools = next;
                            connection.mark_tools_changed();
                        }
                        json!({"tools": tools.iter().map(|name| json!({"name":name,"inputSchema":{"type":"object"}})).collect::<Vec<_>>()})
                    }
                    _ => json!({}),
                };
                Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let root = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let mut sessions = Vec::new();
    for owner in 1..=4 {
        let handle = Arc::new(tokio::sync::Mutex::new(McpService::new(
            registry.clone(),
            owner,
        )));
        {
            let mut service = handle.lock().await;
            service.bind_self(Arc::downgrade(&handle));
            service.bind_registration(Arc::new(RecordingRegistrar::default()), None);
            service
                .attach_session(
                    root.path(),
                    root.path(),
                    &Default::default(),
                    true,
                    &[http_declaration("fx", root.path(), url.clone(), 5000.0)],
                )
                .await
                .unwrap();
            assert_eq!(
                service
                    .wait_for_deferred_attach(std::time::Duration::from_secs(15))
                    .await,
                McpStartupRaceResult::Settled
            );
        }
        sessions.push(handle);
    }
    let refresh = || async {
        for session in &sessions {
            session
                .lock()
                .await
                .handle_server_tools_changed("fx")
                .await
                .unwrap();
        }
    };
    let offered = || async {
        let mut offered = Vec::new();
        for session in &sessions {
            let entry = session.lock().await.connections["fx"].entry.clone();
            let known = entry.lock().await.known_tool_names.clone();
            offered.push(known.unwrap_or_default());
        }
        offered
    };
    let shared = sessions[0].lock().await.connections["fx"].entry.clone();
    let connection = shared.lock().await.connection.clone();
    for session in &sessions {
        let entry = session.lock().await.connections["fx"].entry.clone();
        assert!(Arc::ptr_eq(&connection, &entry.lock().await.connection));
    }
    refresh().await;

    let before = script.lock().unwrap().lists;
    script.lock().unwrap().tools = vec!["fixture", "added"];
    connection.mark_tools_changed();
    refresh().await;
    assert_eq!(script.lock().unwrap().lists - before, 1);
    for names in offered().await {
        assert!(names.iter().any(|name| name.contains("added")), "{names:?}");
    }

    // The server answers the first change with a list its second change has already replaced.
    let before = script.lock().unwrap().lists;
    {
        let mut script = script.lock().unwrap();
        script.tools = vec!["fixture", "outdated"];
        script.changes_while_answering = Some((connection.clone(), vec!["fixture", "newest"]));
    }
    connection.mark_tools_changed();
    refresh().await;
    refresh().await;
    assert_eq!(script.lock().unwrap().lists - before, 2);
    for names in offered().await {
        assert!(
            names.iter().any(|name| name.contains("newest")),
            "{names:?}"
        );
        assert!(!names.iter().any(|name| name.contains("outdated")));
    }
    for session in &sessions {
        session.lock().await.dispose().await.unwrap();
    }
    registry.dispose().await.unwrap();
    server.abort();
}

/// A legacy stdio server for `node -e` whose `initialize` waits until the file `MAHO_START_GATE` names exists and
/// whose `tools/list` offers the one tool `MAHO_TOOL_NAME` names.
const FOLDER_FREE_SERVER: &str = r#"const fs=require('node:fs'); const readline=require('node:readline'); const send=x=>process.stdout.write(JSON.stringify(x)+'\n'); readline.createInterface({input:process.stdin}).on('line',line=>{const x=JSON.parse(line); if(x.id===undefined||x.method===undefined) return; const ok=result=>send({jsonrpc:'2.0',id:x.id,result}); if(x.method==='server/discover'){send({jsonrpc:'2.0',id:x.id,error:{code:-32601,message:'Method not found'}}); return;} if(x.method==='initialize'){const gate=process.env.MAHO_START_GATE; const reply=()=>ok({protocolVersion:'2025-11-25',capabilities:{tools:{}},serverInfo:{name:'fx',version:'1'}}); const wait=()=>{if(!gate||fs.existsSync(gate)){reply();}else{setTimeout(wait,10);}}; wait(); return;} if(x.method==='tools/list'){ok({tools:[{name:process.env.MAHO_TOOL_NAME||'tool_a',inputSchema:{type:'object'}}]}); return;} if(x.method==='resources/list'){ok({resources:[]}); return;} if(x.method==='resources/templates/list'){ok({resourceTemplates:[]}); return;} if(x.method==='prompts/list'){ok({prompts:[]}); return;} ok({});});"#;

fn folder_free_declaration(
    cwd: &std::path::Path,
    gate: &std::path::Path,
    tool: &str,
) -> maho_ext_api::RegisteredMcpServerDeclaration {
    maho_ext_api::RegisteredMcpServerDeclaration {
        name: "fx".into(),
        config: maho_ext_api::McpServerDeclaration {
            transport: Some(maho_ext_api::McpTransport::Stdio),
            command: Some(support::node()),
            args: Some(vec!["-e".into(), FOLDER_FREE_SERVER.into()]),
            env: Some(std::collections::BTreeMap::from([
                (
                    "MAHO_START_GATE".to_owned(),
                    gate.to_string_lossy().into_owned(),
                ),
                ("MAHO_TOOL_NAME".to_owned(), tool.to_owned()),
            ])),
            exposure: Some(maho_ext_api::McpExposure::Direct),
            ..Default::default()
        },
        extension_path: "fixture".into(),
        registration_cwd: cwd.into(),
    }
}

/// Attach one session in `folder` to the local extension server above.
async fn attach_folder_free_session(
    root: &std::path::Path,
    agent_dir: &std::path::Path,
    folder: &str,
    gate: &std::path::Path,
    tool: &str,
) -> (
    Arc<tokio::sync::Mutex<McpService>>,
    Arc<HostMcpRegistry>,
    Arc<RecordingRegistrar>,
) {
    let cwd = root.join(folder);
    std::fs::create_dir_all(&cwd).unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let handle = Arc::new(tokio::sync::Mutex::new(McpService::new(
        registry.clone(),
        1,
    )));
    let recording = Arc::new(RecordingRegistrar::default());
    let registrar: Arc<dyn McpToolRegistrar> = recording.clone();
    {
        let mut service = handle.lock().await;
        service.bind_self(Arc::downgrade(&handle));
        service.bind_registration(registrar, None);
    }
    let declaration = folder_free_declaration(&cwd, gate, tool);
    handle
        .lock()
        .await
        .attach_session(&cwd, agent_dir, &Default::default(), true, &[declaration])
        .await
        .unwrap();
    (handle, registry, recording)
}

// senpi#9601: an extension's local server starts in the session's folder, and its catalog saved in another folder
// also serves the first request; the server is then asked again in the background.
#[tokio::test]
async fn a_local_extension_servers_saved_catalog_serves_a_new_folder_and_refreshes_in_background() {
    let root = tempfile::tempdir().unwrap();
    let agent_dir = root.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let gate = root.path().join("start");
    std::fs::write(&gate, "").unwrap();
    let (first, first_registry, first_recording) =
        attach_folder_free_session(root.path(), &agent_dir, "one", &gate, "tool_a").await;
    let (deferred, deferred_reg) = {
        let service = first.lock().await;
        (service.deferred_attach(), service.deferred_registration())
    };
    let timeout = std::time::Duration::from_secs(15);
    assert_eq!(deferred.wait(timeout).await, McpStartupRaceResult::Settled);
    assert_eq!(
        deferred_reg.wait(timeout).await,
        McpStartupRaceResult::Settled
    );
    let saved = first_recording.registered.lock().unwrap().clone();
    assert!(
        saved.iter().any(|name| name == "mcp_fx_tool_a"),
        "{saved:?}"
    );
    first.lock().await.dispose().await.unwrap();
    first_registry.dispose().await.unwrap();
    std::fs::remove_file(&gate).unwrap();

    let (second, second_registry, second_recording) =
        attach_folder_free_session(root.path(), &agent_dir, "two", &gate, "tool_a").await;
    let served = second_recording.registered.lock().unwrap().clone();
    assert!(
        served.iter().any(|name| name == "mcp_fx_tool_a"),
        "the saved catalog serves the first request in a new folder: {served:?}"
    );
    std::fs::write(&gate, "").unwrap();
    let (deferred, deferred_reg) = {
        let service = second.lock().await;
        (service.deferred_attach(), service.deferred_registration())
    };
    let timeout = std::time::Duration::from_secs(15);
    assert_eq!(deferred.wait(timeout).await, McpStartupRaceResult::Settled);
    assert_eq!(
        deferred_reg.wait(timeout).await,
        McpStartupRaceResult::Settled
    );
    assert_eq!(
        second.lock().await.connections["fx"]
            .entry
            .lock()
            .await
            .connection
            .state(),
        ServerConnectionState::Connected
    );
    let after = second_recording.registered.lock().unwrap().clone();
    assert!(
        after.iter().any(|name| name == "mcp_fx_tool_a"),
        "{after:?}"
    );
    second.lock().await.dispose().await.unwrap();
    second_registry.dispose().await.unwrap();
}

// senpi#9601: the saved catalog belongs to the server, not to its name alone.
#[tokio::test]
async fn a_local_servers_saved_catalog_does_not_serve_another_server_under_the_same_name() {
    let root = tempfile::tempdir().unwrap();
    let agent_dir = root.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let gate = root.path().join("start");
    std::fs::write(&gate, "").unwrap();
    let (first, first_registry, _) =
        attach_folder_free_session(root.path(), &agent_dir, "one", &gate, "tool_a").await;
    let (deferred, deferred_reg) = {
        let service = first.lock().await;
        (service.deferred_attach(), service.deferred_registration())
    };
    let timeout = std::time::Duration::from_secs(15);
    assert_eq!(deferred.wait(timeout).await, McpStartupRaceResult::Settled);
    assert_eq!(
        deferred_reg.wait(timeout).await,
        McpStartupRaceResult::Settled
    );
    first.lock().await.dispose().await.unwrap();
    first_registry.dispose().await.unwrap();
    std::fs::remove_file(&gate).unwrap();

    let (other, other_registry, other_recording) =
        attach_folder_free_session(root.path(), &agent_dir, "two", &gate, "tool_b").await;
    let served = other_recording.registered.lock().unwrap().clone();
    assert!(
        served.is_empty(),
        "another server's catalog is not served: {served:?}"
    );
    std::fs::write(&gate, "").unwrap();
    let (deferred, deferred_reg) = {
        let service = other.lock().await;
        (service.deferred_attach(), service.deferred_registration())
    };
    let timeout = std::time::Duration::from_secs(15);
    assert_eq!(deferred.wait(timeout).await, McpStartupRaceResult::Settled);
    assert_eq!(
        deferred_reg.wait(timeout).await,
        McpStartupRaceResult::Settled
    );
    let after = other_recording.registered.lock().unwrap().clone();
    assert!(
        after.iter().any(|name| name == "mcp_fx_tool_b"),
        "{after:?}"
    );
    other.lock().await.dispose().await.unwrap();
    other_registry.dispose().await.unwrap();
}
