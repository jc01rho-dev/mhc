use crate::support;
use maho_ext_mcp::{
    host_registry::HostMcpRegistry,
    service::McpService,
    service_types::{McpLifecycleState, McpUnspawnedState},
};
use std::{collections::BTreeMap, sync::Arc};
#[tokio::test]
async fn skill_attachment_retains_matching_connections_and_system_precedence() {
    use maho_ext_mcp::{config_schema::*, skills::*};
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let mut service = McpService::new(registry.clone(), 1);
    let mut declared = SkillMcpDeclarations::default();
    std::fs::write(
        cwd.path().join("mcp.json"),
        serde_json::json!({"mcpServers":{"skill":{"command":"/missing/lazy"}}}).to_string(),
    )
    .unwrap();
    declared.servers.insert(
        "skill".into(),
        SkillServerDecl {
            skill_name: "fixture".into(),
            scope: Some("project".into()),
            provenance: None,
            allowed_set: None,
            skill_path: cwd.path().join("SKILL.md"),
            raw: serde_json::json!({"command":"/missing/lazy"}),
            source_path: cwd.path().join("mcp.json"),
            include_tools_by_skill: Default::default(),
        },
    );
    assert!(
        service
            .attach_skill_mcp_servers(&declared)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(service.config.is_none());
    let system = maho_ext_api::RegisteredMcpServerDeclaration {
        name: "system".into(),
        config: maho_ext_api::McpServerDeclaration {
            command: Some("/missing/system".into()),
            ..Default::default()
        },
        extension_path: "extension".into(),
        registration_cwd: cwd.path().into(),
    };
    service
        .attach_session(
            cwd.path(),
            root.path(),
            &BTreeMap::from([("FIXTURE_ENV".into(), "retained".into())]),
            true,
            &[system],
        )
        .await
        .unwrap();
    service.attach_skill_mcp_servers(&declared).await.unwrap();
    let physical = service.connections["skill"]
        .entry
        .lock()
        .await
        .connection
        .clone();
    let config = service.config.as_ref().unwrap().servers["skill"]
        .config
        .as_ref()
        .unwrap();
    assert_eq!(config.exposure, Some(Exposure::Search));
    assert_eq!(config.direct_tools, Some(DirectTools::Patterns(vec![])));
    assert!(physical.get_root_pid().is_none());
    service.attach_skill_mcp_servers(&declared).await.unwrap();
    assert!(Arc::ptr_eq(
        &physical,
        &service.connections["skill"].entry.lock().await.connection
    ));
    declared.servers.get_mut("skill").unwrap().raw["command"] =
        serde_json::json!("/missing/changed");
    std::fs::write(
        cwd.path().join("mcp.json"),
        serde_json::json!({"mcpServers":{"skill":{"command":"/missing/changed"}}}).to_string(),
    )
    .unwrap();
    declared.servers.insert(
        "system".into(),
        SkillServerDecl {
            skill_name: "fixture".into(),
            scope: Some("project".into()),
            provenance: None,
            allowed_set: None,
            skill_path: cwd.path().join("SKILL.md"),
            raw: serde_json::json!({"command":"/missing/collision"}),
            source_path: cwd.path().join("mcp.json"),
            include_tools_by_skill: Default::default(),
        },
    );
    assert_eq!(
        service
            .attach_skill_mcp_servers(&declared)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(!Arc::ptr_eq(
        &physical,
        &service.connections["skill"].entry.lock().await.connection
    ));
    assert_eq!(
        service.config.as_ref().unwrap().servers["system"].source,
        McpServerSource::Extension
    );
    service.dispose().await.unwrap();
    registry.dispose().await.unwrap();
    assert_eq!(registry.size(), 0);
}
#[tokio::test]
async fn repeated_attach_retains_connections_and_disabled_config_detaches_them() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let mut service = McpService::new(registry.clone(), 1);
    service
        .attach_session(cwd.path(), root.path(), &BTreeMap::new(), true, &[])
        .await
        .unwrap();
    assert!(service.server_snapshots().await.is_empty());
    assert!(service.connect_server("missing").await.is_err());
    assert!(service.reconnect_server("missing").await.is_err());
    let declaration = maho_ext_api::RegisteredMcpServerDeclaration {
        name: "fixture".into(),
        config: maho_ext_api::McpServerDeclaration {
            transport: Some(maho_ext_api::McpTransport::Stdio),
            command: Some(support::node()),
            args: Some(vec![support::senpi(
                "packages/coding-agent/test/mcp/fixtures/stdio-server.ts",
            )]),
            ..Default::default()
        },
        extension_path: "fixture-extension".into(),
        registration_cwd: cwd.path().into(),
    };
    service
        .attach_session(
            cwd.path(),
            root.path(),
            &BTreeMap::new(),
            true,
            std::slice::from_ref(&declaration),
        )
        .await
        .unwrap();
    assert_eq!(registry.size(), 1);
    let physical = service.connections["fixture"]
        .entry
        .lock()
        .await
        .connection
        .clone();
    service.connect_server("fixture").await.unwrap();
    assert!(!matches!(
        service.server_snapshots().await[0].lifecycle_state,
        McpLifecycleState::Other(McpUnspawnedState::NotSpawned)
    ));
    let (_, tools) = service.test_server("fixture").await.unwrap();
    assert!(tools > 0);
    assert_eq!(service.server_snapshots().await[0].counters.call_count, 1);
    let wire = service.wire_status_snapshot().await;
    assert_eq!(wire.servers.len(), 1);
    assert_eq!(wire.servers[0].name, "fixture");
    assert!(!wire.servers[0].tools.is_empty());
    assert!(wire.servers[0].server_info.is_some());
    service
        .attach_session(
            cwd.path(),
            root.path(),
            &BTreeMap::new(),
            true,
            std::slice::from_ref(&declaration),
        )
        .await
        .unwrap();
    assert!(Arc::ptr_eq(
        &physical,
        &service.connections["fixture"].entry.lock().await.connection
    ));
    let mut disabled = declaration;
    disabled.config.enabled = Some(false);
    service
        .attach_session(cwd.path(), root.path(), &BTreeMap::new(), true, &[disabled])
        .await
        .unwrap();
    assert_eq!(registry.size(), 1);
    assert!(service.connections.is_empty());
    registry.dispose().await.unwrap();
    assert_eq!(registry.size(), 0);
    service.dispose().await.unwrap();
    let eager = maho_ext_api::RegisteredMcpServerDeclaration {
        name: "eager".into(),
        config: maho_ext_api::McpServerDeclaration {
            transport: Some(maho_ext_api::McpTransport::Stdio),
            command: Some(support::node()),
            args: Some(vec![support::senpi(
                "packages/coding-agent/test/mcp/fixtures/stdio-server.ts",
            )]),
            lifecycle: Some(maho_ext_api::McpLifecycle::Eager),
            startup_timeout_ms: Some(0.0),
            ..Default::default()
        },
        extension_path: "fixture-extension".into(),
        registration_cwd: cwd.path().into(),
    };
    service
        .attach_session(cwd.path(), root.path(), &BTreeMap::new(), true, &[eager])
        .await
        .unwrap();
    assert_eq!(
        service
            .wait_for_deferred_attach(std::time::Duration::from_secs(15))
            .await,
        maho_ext_mcp::startup_race::McpStartupRaceResult::Settled
    );
    assert!(
        service.connections["eager"]
            .entry
            .lock()
            .await
            .cached_catalog
            .is_some()
    );
    service.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}
#[tokio::test]
async fn session_instructions_prefer_live_values_and_fall_back_only_when_disconnected() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut service = McpService::new(Arc::new(HostMcpRegistry::default()), 1);
    let declaration = maho_ext_api::RegisteredMcpServerDeclaration {
        name: "instructions".into(),
        config: maho_ext_api::McpServerDeclaration {
            transport: Some(maho_ext_api::McpTransport::Stdio),
            command: Some(support::node()),
            args: Some(vec![
                support::senpi("packages/coding-agent/test/mcp/fixtures/stdio-server.ts"),
                "--instructions".into(),
                "cached".into(),
            ]),
            ..Default::default()
        },
        extension_path: "fixture-extension".into(),
        registration_cwd: cwd.path().into(),
    };
    service
        .attach_session(
            cwd.path(),
            root.path(),
            &BTreeMap::new(),
            true,
            &[declaration],
        )
        .await
        .unwrap();
    service.connect_server("instructions").await.unwrap();
    let connection = service.connections["instructions"]
        .entry
        .lock()
        .await
        .connection
        .clone();
    let client = connection.client().unwrap();
    *client.instructions.write().await = Some("live".into());
    let live =
        maho_ext_mcp::instructions::refresh_mcp_instructions_for_session(&service, None).await;
    assert!(live.contains("live"));
    assert!(!live.contains("cached"));
    *client.instructions.write().await = None;
    assert!(
        maho_ext_mcp::instructions::refresh_mcp_instructions_for_session(&service, None)
            .await
            .is_empty()
    );
    connection.bump_generation().await.unwrap();
    assert!(
        maho_ext_mcp::instructions::refresh_mcp_instructions_for_session(&service, None)
            .await
            .contains("cached")
    );
    service.dispose().await.unwrap();
    service.registry.dispose().await.unwrap();
}
#[tokio::test]
async fn native_tool_search_setting_and_gate_follow_the_resolved_config() {
    use maho_ext_mcp::config_schema::NativeToolSearch;
    let cases: [(Option<&str>, bool, Option<NativeToolSearch>); 4] = [
        (None, false, None),
        (
            Some("auto"),
            true,
            Some(NativeToolSearch::Auto("auto".into())),
        ),
        (Some("true"), true, Some(NativeToolSearch::Enabled(true))),
        (Some("false"), false, Some(NativeToolSearch::Enabled(false))),
    ];
    for (raw, expected_enabled, expected_setting) in cases {
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let settings = match raw {
            Some(value) => {
                serde_json::json!({"settings":{"nativeToolSearch":if value=="auto" {serde_json::json!("auto")}else {serde_json::json!(value=="true")}}})
            }
            _ => serde_json::json!({}),
        };
        std::fs::write(root.path().join("mcp.json"), settings.to_string()).unwrap();
        let registry = Arc::new(HostMcpRegistry::default());
        let mut service = McpService::new(registry.clone(), 1);
        assert!(!service.native_tool_search_gate().enabled());
        service
            .attach_session(cwd.path(), root.path(), &BTreeMap::new(), true, &[])
            .await
            .unwrap();
        assert_eq!(
            service.native_tool_search_setting(),
            expected_setting,
            "setting for {raw:?}"
        );
        assert_eq!(
            service.native_tool_search_gate().enabled(),
            expected_enabled,
            "gate for {raw:?}"
        );
        let shared = service.native_tool_search_gate();
        assert_eq!(shared.enabled(), expected_enabled);
        service.dispose().await.unwrap();
        registry.dispose().await.unwrap();
    }
}
#[tokio::test]
async fn two_services_share_the_transport_and_detach_independently() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let mut first = McpService::new(registry.clone(), 1);
    let mut second = McpService::new(registry.clone(), 2);
    let declaration = maho_ext_api::RegisteredMcpServerDeclaration {
        name: "shared".into(),
        config: maho_ext_api::McpServerDeclaration {
            transport: Some(maho_ext_api::McpTransport::Stdio),
            command: Some(support::node()),
            args: Some(vec![support::senpi(
                "packages/coding-agent/test/mcp/fixtures/stdio-server.ts",
            )]),
            ..Default::default()
        },
        extension_path: "fixture".into(),
        registration_cwd: cwd.path().into(),
    };
    first
        .attach_session(
            cwd.path(),
            root.path(),
            &BTreeMap::new(),
            true,
            std::slice::from_ref(&declaration),
        )
        .await
        .unwrap();
    second
        .attach_session(
            cwd.path(),
            root.path(),
            &BTreeMap::new(),
            true,
            std::slice::from_ref(&declaration),
        )
        .await
        .unwrap();
    let first_connection = first.connections["shared"]
        .entry
        .lock()
        .await
        .connection
        .clone();
    let second_connection = second.connections["shared"]
        .entry
        .lock()
        .await
        .connection
        .clone();
    assert!(Arc::ptr_eq(&first_connection, &second_connection));
    first.connect_server("shared").await.unwrap();
    let pid = first_connection.get_root_pid().unwrap();
    first.dispose().await.unwrap();
    assert!(maho_ext_mcp::process_tree::is_process_alive(pid).await);
    second.connect_server("shared").await.unwrap();
    assert_eq!(second_connection.get_root_pid(), Some(pid));
    let env = BTreeMap::from([("MCP_TEST_OWNER".into(), "changed".into())]);
    second
        .attach_session(cwd.path(), root.path(), &env, true, &[declaration])
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(
        &second_connection,
        &second.connections["shared"].entry.lock().await.connection
    ));
    second.dispose().await.unwrap();
    registry.dispose().await.unwrap();
    assert!(!maho_ext_mcp::process_tree::is_process_alive(pid).await);
}
#[tokio::test]
async fn attach_returns_at_the_startup_race_deadline_while_a_hung_connect_is_still_pending() {
    // Accepts TCP but never answers, so the HTTP initialize hangs until connectTimeoutMs.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let accept = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let mut service = McpService::new(registry.clone(), 1);
    let declaration = maho_ext_api::RegisteredMcpServerDeclaration {
        name: "hung".into(),
        config: maho_ext_api::McpServerDeclaration {
            transport: Some(maho_ext_api::McpTransport::Http),
            url: Some(format!("http://{address}/mcp")),
            auth: Some(maho_ext_api::McpAuth::Disabled),
            lifecycle: Some(maho_ext_api::McpLifecycle::Eager),
            startup_timeout_ms: Some(100.0),
            connect_timeout_ms: Some(3000.0),
            ..Default::default()
        },
        extension_path: "fixture-extension".into(),
        registration_cwd: cwd.path().into(),
    };
    let attach = tokio::time::timeout(
        std::time::Duration::from_millis(1500),
        service.attach_session(
            cwd.path(),
            root.path(),
            &BTreeMap::new(),
            true,
            &[declaration],
        ),
    )
    .await;
    assert!(
        attach
            .expect("attach blocked past the startup race on the hung connect")
            .is_ok()
    );
    assert_eq!(
        service
            .wait_for_deferred_attach(std::time::Duration::ZERO)
            .await,
        maho_ext_mcp::startup_race::McpStartupRaceResult::Timeout
    );
    assert_eq!(
        service
            .wait_for_deferred_attach(std::time::Duration::from_secs(10))
            .await,
        maho_ext_mcp::startup_race::McpStartupRaceResult::Settled
    );
    service.dispose().await.unwrap();
    registry.dispose().await.unwrap();
    accept.abort();
}
fn seed_cache(
    agent_dir: &std::path::Path,
    name: &str,
    declaration: &maho_ext_api::RegisteredMcpServerDeclaration,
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
            tools: vec![serde_json::json!({"name":"tool_1","inputSchema":{"type":"object"}})],
            resources: vec![],
            resource_templates: Vec::new(),
            prompts: vec![],
            instructions: None,
            list_cache_hints: None,
        },
    )
    .expect("write the seeded mcp catalog");
}

#[tokio::test]
async fn wire_status_reports_the_failed_connection_last_error() {
    // service.ts `#captureWireStatusServer`: `lastError` comes from the diagnostic snapshot and is omitted
    // when there is none (service-types.ts `lastError?: string`).
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let mut service = McpService::new(registry.clone(), 1);
    let declaration = maho_ext_api::RegisteredMcpServerDeclaration {
        name: "broken".into(),
        config: maho_ext_api::McpServerDeclaration {
            transport: Some(maho_ext_api::McpTransport::Stdio),
            command: Some("/missing/fixture-command".into()),
            ..Default::default()
        },
        extension_path: "fixture-extension".into(),
        registration_cwd: cwd.path().into(),
    };
    seed_cache(root.path(), "broken", &declaration);
    service
        .attach_session(
            cwd.path(),
            root.path(),
            &BTreeMap::new(),
            true,
            std::slice::from_ref(&declaration),
        )
        .await
        .unwrap();
    let before = service.wire_status_snapshot().await;
    assert_eq!(before.servers[0].last_error, None);
    assert!(
        serde_json::to_value(&before.servers[0])
            .unwrap()
            .get("lastError")
            .is_none()
    );
    assert!(service.connect_server("broken").await.is_err());
    let after = service.wire_status_snapshot().await;
    let expected = service.server_snapshots().await[0].last_error.clone();
    assert!(expected.is_some());
    assert_eq!(after.servers[0].last_error, expected);
    assert_eq!(
        serde_json::to_value(&after.servers[0]).unwrap()["lastError"],
        serde_json::Value::String(expected.unwrap())
    );
    service.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}

/// senpi#7271: disposal waits for a startup continuation still in flight within the disposal deadline; it is never
/// reported as settled, and the wait is abandoned, not skipped, when the deadline passes.
#[tokio::test]
async fn disposal_waits_for_a_pending_startup_continuation() {
    let deferred = maho_ext_mcp::startup_race::McpDeferredAttach::default();
    let settled = Arc::new(tokio::sync::Notify::new());
    let signal = settled.clone();
    deferred.track(async move {
        signal.notified().await;
    });
    assert_eq!(
        deferred.wait(std::time::Duration::from_millis(50)).await,
        maho_ext_mcp::startup_race::McpStartupRaceResult::Timeout,
        "a pending continuation is not settled"
    );
    settled.notify_one();
    assert_eq!(
        deferred.wait(std::time::Duration::from_secs(5)).await,
        maho_ext_mcp::startup_race::McpStartupRaceResult::Settled
    );
}

/// senpi#7498 (upstream 14a2011f09): a reconnecting OAuth server with no saved sign-in sends its request
/// unauthenticated, so the server's 401 challenge is what reports needs_auth with the way back, never a generic
/// failure.
#[tokio::test]
async fn reconnect_of_a_server_without_a_saved_sign_in_reports_needs_auth() {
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
    let cwd = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let mut service = McpService::new(registry.clone(), 1);
    let declaration = maho_ext_api::RegisteredMcpServerDeclaration {
        name: "oauth-gone".into(),
        config: maho_ext_api::McpServerDeclaration {
            transport: Some(maho_ext_api::McpTransport::Http),
            url: Some(format!("http://{address}/mcp")),
            oauth: Some(maho_ext_api::McpOAuth {
                client_id: Some("fixture-client".into()),
                callback_port: None,
                scopes: None,
                client_metadata_url: None,
                auth_server_metadata_url: None,
                flow: None,
            }),
            lifecycle: Some(maho_ext_api::McpLifecycle::Lazy),
            ..Default::default()
        },
        extension_path: "fixture-extension".into(),
        registration_cwd: cwd.path().into(),
    };
    service
        .attach_session(
            cwd.path(),
            root.path(),
            &BTreeMap::new(),
            true,
            std::slice::from_ref(&declaration),
        )
        .await
        .unwrap();
    let result = service.reconnect_server("oauth-gone").await;
    let Err(error) = result else {
        panic!("a server with no saved sign-in cannot reconnect");
    };
    assert!(
        error
            .mcp_failure_cause()
            .is_some_and(maho_ext_mcp::needs_auth::is_mcp_needs_auth_error),
        "{error}"
    );
    service.dispose().await.unwrap();
    registry.dispose().await.unwrap();
    stop.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

/// service.ts `reconnectServer`: a reconnect for a server that is not configured names it instead of resolving
/// quietly.
#[tokio::test]
async fn reconnect_of_an_unknown_server_names_it() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let mut service = McpService::new(registry.clone(), 1);
    service
        .attach_session(cwd.path(), root.path(), &BTreeMap::new(), true, &[])
        .await
        .unwrap();
    let Err(error) = service.reconnect_server("absent").await else {
        panic!("unknown server cannot reconnect");
    };
    assert!(error.to_string().contains("Unknown MCP server"), "{error}");
    service.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}

/// senpi#7271 (review MEDIUM 2): `dispose()` itself waits for a startup continuation still in flight — it is not
/// reported as settled — and returns only once the continuation has settled.
#[tokio::test]
async fn dispose_waits_for_a_pending_startup_continuation_before_it_returns() {
    use maho_ext_mcp::startup_race::MCP_DEFERRED_DISPOSE_TIMEOUT_ENV;
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let mut service = McpService::new(registry.clone(), 1);
    service
        .attach_session(
            cwd.path(),
            root.path(),
            &BTreeMap::from([(
                MCP_DEFERRED_DISPOSE_TIMEOUT_ENV.to_owned(),
                "5000".to_owned(),
            )]),
            true,
            &[],
        )
        .await
        .unwrap();
    let pending = Arc::new(tokio::sync::Notify::new());
    let started = Arc::new(tokio::sync::Notify::new());
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (released, entered, done) = (pending.clone(), started.clone(), finished.clone());
    service.deferred_attach().track(async move {
        entered.notify_one();
        released.notified().await;
        done.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    // Wait for the continuation to actually start, then dispose: the assertions are event-driven, not timed.
    started.notified().await;
    let dispose = tokio::spawn(async move {
        service.dispose().await.unwrap();
    });
    tokio::task::yield_now().await;
    assert!(
        !dispose.is_finished(),
        "disposal returned while a startup continuation was still pending"
    );
    assert!(!finished.load(std::sync::atomic::Ordering::SeqCst));
    pending.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(10), dispose)
        .await
        .expect("disposal returns once the continuation settles")
        .expect("dispose task");
    assert!(
        finished.load(std::sync::atomic::Ordering::SeqCst),
        "the continuation was awaited, not abandoned"
    );
    registry.dispose().await.unwrap();
}

/// senpi#7271 (service.ts `whenAttachSettled`): disposal waits for the startup continuations within the disposal
/// deadline, never for the registrations they queued: those first take the service lock, which disposal holds (index.rs
/// disposes under it), so waiting for one could only spend the deadline. A continuation that settles 400ms in ends the
/// wait there, with a registration still pending.
#[tokio::test(start_paused = true)]
async fn dispose_waits_for_startup_work_but_not_for_the_registrations_it_queued() {
    use maho_ext_mcp::startup_race::MCP_DEFERRED_DISPOSE_TIMEOUT_ENV;
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let mut service = McpService::new(registry.clone(), 1);
    service
        .attach_session(
            cwd.path(),
            root.path(),
            &BTreeMap::from([(
                MCP_DEFERRED_DISPOSE_TIMEOUT_ENV.to_owned(),
                "1000".to_owned(),
            )]),
            true,
            &[],
        )
        .await
        .unwrap();
    service.deferred_attach().track(async {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    });
    let pending = Arc::new(tokio::sync::Notify::new());
    let never = pending.clone();
    service.deferred_registration().track(async move {
        never.notified().await;
    });
    let started = tokio::time::Instant::now();
    service.dispose().await.unwrap();
    let waited = started.elapsed();
    assert!(
        waited >= std::time::Duration::from_millis(400)
            && waited < std::time::Duration::from_millis(1000),
        "disposal waits for the startup work only: {waited:?}"
    );
    registry.dispose().await.unwrap();
}

fn rekey_secret(tag: &str, generation: usize) -> String {
    format!("synthetic/{tag} rekey {generation}")
}

/// Where a reconnect through re-keys starts.
#[derive(Clone, Copy)]
enum ReconnectStart {
    /// The startup connect failed, so the reconnect's own attempt connects and meets the first re-key. An HTTP
    /// server's connection is shared, and a connected shared one is renewed without a new `initialize`.
    Failed,
    /// The credential was rotated before the reconnect started.
    Stale,
}

fn rekey_env_name(tag: &str) -> String {
    format!("MCP_REKEY_{}_TOKEN", tag.replace('-', "_"))
}

/// One manual reconnect through credential re-keys (senpi#7650/#7655/#7663): an eager HTTP bearer server
/// (`bearerTokenEnv`), so the credential identity `credentialsCurrent` reads is the token, not a file reference.
/// Once the reconnect starts, the stub rotates the token each time it answers an `initialize`, `rekeys` times, so
/// every re-key lands inside a connect the reconnect waits on. Returns the outcome, the bearer token of every
/// `initialize` the reconnect caused, and the credential that is current at the end.
async fn reconnect_through_rekeys(
    tag: &str,
    start: ReconnectStart,
    rekeys: usize,
) -> (
    Result<(), maho_ext_mcp::service::McpServiceError>,
    Vec<String>,
    String,
) {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let agent = tempfile::tempdir().expect("agent dir");
    let env_name = rekey_env_name(tag);
    // The token lives in the process environment only: a session-env value takes precedence where the transport and
    // the credential identity read it (transport.rs create_mcp_transport_spec, catalog_identity.rs credential_material),
    // so rotating the process value would change nothing.
    maho_process_env::apply(
        &std::collections::HashMap::new(),
        &std::collections::HashMap::from([(env_name.clone(), rekey_secret(tag, 0))]),
    );
    let armed = Arc::new(AtomicBool::new(false));
    let remaining = Arc::new(AtomicUsize::new(0));
    let generation = Arc::new(AtomicUsize::new(0));
    let initializes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let refuse_startup = matches!(start, ReconnectStart::Failed);
    let stub = {
        let (tag, env_name, armed, remaining, generation, initializes) = (
            tag.to_owned(),
            env_name.clone(),
            armed.clone(),
            remaining.clone(),
            generation.clone(),
            initializes.clone(),
        );
        crate::reference_support::HeaderStub::start_with(move |authorization| {
            if !armed.load(Ordering::SeqCst) {
                return !refuse_startup;
            }
            initializes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(
                    authorization
                        .and_then(|value| value.strip_prefix("Bearer "))
                        .unwrap_or_default()
                        .to_owned(),
                );
            if remaining
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok()
            {
                let next = generation.fetch_add(1, Ordering::SeqCst) + 1;
                // `apply` diffs against the snapshot, so only this key is written; each token name is unique to its test.
                maho_process_env::apply(
                    &std::collections::HashMap::from([(
                        env_name.clone(),
                        rekey_secret(&tag, next - 1),
                    )]),
                    &std::collections::HashMap::from([(
                        env_name.clone(),
                        rekey_secret(&tag, next),
                    )]),
                );
            }
            true
        })
        .await
    };
    std::fs::write(
        agent.path().join("mcp.json"),
        serde_json::json!({"mcpServers":{"fx":{
            "type":"http","url":stub.url,"bearerTokenEnv":env_name,
            "exposure":"direct","lifecycle":"eager","connectTimeoutMs":5000,"startupTimeoutMs":30000
        }}})
        .to_string(),
    )
    .expect("write mcp.json");
    let registry = Arc::new(HostMcpRegistry::default());
    let mut service = McpService::new(registry.clone(), 7655);
    service
        .attach_session(agent.path(), agent.path(), &BTreeMap::new(), true, &[])
        .await
        .expect("attach");
    // The attach's startup connect has settled (connected, or refused for `Failed`), so no `initialize` of the setup
    // reaches the record.
    assert_eq!(
        service
            .deferred_attach()
            .wait(std::time::Duration::from_secs(30))
            .await,
        maho_ext_mcp::startup_race::McpStartupRaceResult::Settled
    );
    if matches!(start, ReconnectStart::Stale) {
        generation.store(1, Ordering::SeqCst);
        maho_process_env::apply(
            &std::collections::HashMap::from([(env_name.clone(), rekey_secret(tag, 0))]),
            &std::collections::HashMap::from([(env_name.clone(), rekey_secret(tag, 1))]),
        );
    }
    remaining.store(rekeys, Ordering::SeqCst);
    armed.store(true, Ordering::SeqCst);
    let result = service.reconnect_server("fx").await;
    let seen = initializes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let current = rekey_secret(tag, generation.load(Ordering::SeqCst));
    service.dispose().await.expect("dispose");
    registry.dispose().await.expect("dispose registry");
    stub.close().await;
    (result, seen, current)
}

/// senpi#7655/#7663: a manual reconnect of a server whose startup connect failed connects in its own attempt; a re-key
/// that lands during that attempt retires the connection it acted on, so the reconnect follows the connection that is
/// current and acts on it with the rotated credential.
#[tokio::test]
async fn reconnect_follows_a_rekey_that_lands_during_its_attempt() {
    let (result, seen, current) =
        reconnect_through_rekeys("7655-live", ReconnectStart::Failed, 1).await;
    result.unwrap();
    assert_eq!(current, rekey_secret("7655-live", 1));
    assert_eq!(
        seen.first(),
        Some(&rekey_secret("7655-live", 0)),
        "{seen:?}"
    );
    assert_eq!(seen.last(), Some(&current), "{seen:?}");
}

/// senpi#7650: re-keying a connection that was already stale when the reconnect started spends none of the re-key
/// budget, so two re-keys during the reconnect are still followed to the live connection.
#[tokio::test]
async fn reconnect_of_a_stale_connection_keeps_its_whole_rekey_budget() {
    let (result, seen, current) =
        reconnect_through_rekeys("7650-budget", ReconnectStart::Stale, 2).await;
    result.unwrap();
    assert_eq!(current, rekey_secret("7650-budget", 3));
    assert_eq!(seen.last(), Some(&current), "{seen:?}");
}

/// senpi#7650 (fixes #7648): past three re-keys in a row the reconnect stops acting on a moving target and names the
/// way back.
#[tokio::test]
async fn reconnect_gives_up_after_three_rekeys_in_a_row() {
    let (result, seen, current) =
        reconnect_through_rekeys("7650-bound", ReconnectStart::Stale, 3).await;
    let Err(error) = result else {
        panic!("a reconnect whose credentials keep re-keying must not report success: {seen:?}");
    };
    let message = error.to_string();
    assert!(
        message.contains("kept re-keying its credentials during the reconnect (3 times in a row)")
            && message.contains("run /mcp reconnect fx again"),
        "{message}"
    );
    assert!(!seen.contains(&current), "{seen:?}");
}

// A restricted session role loads only the builtin MCP extension's servers: another extension's
// server never reaches the session config or a connection, while an unrestricted session keeps it.
#[tokio::test]
async fn a_restricted_role_syncs_only_the_builtin_extension_servers() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let declaration =
        |name: &str, extension_path: &str| maho_ext_api::RegisteredMcpServerDeclaration {
            name: name.into(),
            config: maho_ext_api::McpServerDeclaration {
                command: Some(format!("/missing/{name}")),
                ..Default::default()
            },
            extension_path: extension_path.into(),
            registration_cwd: cwd.path().into(),
        };
    let declarations = [
        declaration("builtin", maho_ext_mcp::config::BUILTIN_MCP_EXTENSION_PATH),
        declaration("other", "fixture-extension"),
    ];

    let mut open = McpService::new(registry.clone(), 1);
    open.attach_session(
        cwd.path(),
        root.path(),
        &BTreeMap::new(),
        true,
        &declarations,
    )
    .await
    .unwrap();
    assert!(open.connections.contains_key("other"));

    let mut restricted = McpService::new(registry.clone(), 2);
    restricted.restrict_to_builtin_servers();
    restricted
        .attach_session(
            cwd.path(),
            root.path(),
            &BTreeMap::new(),
            true,
            &declarations,
        )
        .await
        .unwrap();
    assert_eq!(restricted.server_names(), vec!["builtin".to_owned()]);
    assert!(restricted.connections.contains_key("builtin"));
    assert!(!restricted.connections.contains_key("other"));

    open.dispose().await.unwrap();
    restricted.dispose().await.unwrap();
    registry.dispose().await.unwrap();
}

/// senpi#8251 (2514-mcp-session-binding.test.ts): a session's system prompt carries only the instructions of the
/// servers it declares, so a server one project declares never reaches a peer session's prompt.
#[tokio::test]
async fn session_instructions_carry_only_the_servers_that_session_declares() {
    use maho_ext_mcp::instructions::{
        inject_mcp_instructions_for_session, refresh_mcp_instructions_for_session,
    };
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let peer = tempfile::tempdir().unwrap();
    let mut service = McpService::new(Arc::new(HostMcpRegistry::default()), 1);
    let declaration =
        |name: &str, instructions: &str| maho_ext_api::RegisteredMcpServerDeclaration {
            name: name.into(),
            config: maho_ext_api::McpServerDeclaration {
                transport: Some(maho_ext_api::McpTransport::Stdio),
                command: Some(support::node()),
                args: Some(vec![
                    support::senpi("packages/coding-agent/test/mcp/fixtures/stdio-server.ts"),
                    "--instructions".into(),
                    instructions.into(),
                ]),
                ..Default::default()
            },
            extension_path: "fixture-extension".into(),
            registration_cwd: cwd.path().into(),
        };
    // Alpha declares the shared server and one of its own; bravo, in another project, declares only the shared one.
    // The session is bound before its attach, as the session_start hook does.
    service.session_binding().bind_session("alpha");
    service
        .attach_session(
            cwd.path(),
            root.path(),
            &BTreeMap::new(),
            true,
            &[
                declaration("fx", "shared fx guidance"),
                declaration("extra", "alpha-only guidance"),
            ],
        )
        .await
        .unwrap();
    // A block built before the servers connect must not stick: the turn after the connect carries them.
    refresh_mcp_instructions_for_session(&service, Some("alpha")).await;
    for name in ["fx", "extra"] {
        service.connect_server(name).await.unwrap();
    }
    let alpha = inject_mcp_instructions_for_session(&service, "base", Some("alpha"))
        .await
        .expect("alpha's prompt carries its servers' instructions");
    assert!(
        alpha.contains("<mcp_instructions server=\"extra\">"),
        "{alpha}"
    );
    assert!(
        alpha.contains("<mcp_instructions server=\"fx\">"),
        "{alpha}"
    );
    // A changed live value reaches the next turn's prompt.
    let connection = service.connections["fx"]
        .entry
        .lock()
        .await
        .connection
        .clone();
    let client = connection.client().unwrap();
    *client.instructions.write().await = Some("rotated fx guidance".into());
    let rotated = inject_mcp_instructions_for_session(&service, "base", Some("alpha"))
        .await
        .expect("alpha's prompt carries its servers' instructions");
    assert!(rotated.contains("rotated fx guidance"), "{rotated}");
    // Without a session id, the first read builds the merged view.
    let merged = inject_mcp_instructions_for_session(&service, "base", None)
        .await
        .expect("the merged view carries every server's instructions");
    assert!(
        merged.contains("<mcp_instructions server=\"extra\">"),
        "{merged}"
    );

    service.session_binding().bind_session("bravo");
    service
        .attach_session(
            peer.path(),
            root.path(),
            &BTreeMap::new(),
            true,
            &[declaration("fx", "shared fx guidance")],
        )
        .await
        .unwrap();
    let bravo = inject_mcp_instructions_for_session(&service, "base", Some("bravo"))
        .await
        .expect("bravo's prompt carries the shared server's instructions");
    assert!(
        bravo.contains("<mcp_instructions server=\"fx\">"),
        "{bravo}"
    );
    assert!(!bravo.contains("alpha-only guidance"), "{bravo}");
    // The replaced binding's session keeps no block, and a rebuild for it never borrows bravo's servers.
    assert_eq!(service.mcp_instructions(Some("alpha")), "");
    assert_eq!(
        inject_mcp_instructions_for_session(&service, "base", Some("alpha")).await,
        None
    );
    service.dispose().await.unwrap();
    assert_eq!(service.mcp_instructions(Some("bravo")), "");
    assert_eq!(service.mcp_instructions(None), "");
    service.registry.dispose().await.unwrap();
}

/// #986: disposing while a cold server's startup connect is still in flight must cancel that
/// connect and return promptly instead of spending the deferred-dispose deadline on a connect
/// the session never asked to finish.
#[tokio::test]
async fn dispose_cancels_an_in_flight_startup_connect() {
    use axum::{Router, http::StatusCode, routing::post};
    use maho_ext_mcp::startup_race::MCP_DEFERRED_DISPOSE_TIMEOUT_ENV;
    use std::time::{Duration, Instant};

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (handler_entered, handler_release) = (entered.clone(), release.clone());
    let app = Router::new().route(
        "/mcp",
        post(move || {
            let entered = handler_entered.clone();
            let release = handler_release.clone();
            async move {
                entered.notify_one();
                release.notified().await;
                StatusCode::ACCEPTED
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
    let cwd = tempfile::tempdir().unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let mut service = McpService::new(registry.clone(), 1);
    let declaration = maho_ext_api::RegisteredMcpServerDeclaration {
        name: "cold-remote".into(),
        config: maho_ext_api::McpServerDeclaration {
            transport: Some(maho_ext_api::McpTransport::Http),
            url: Some(format!("http://{address}/mcp")),
            lifecycle: Some(maho_ext_api::McpLifecycle::Lazy),
            ..Default::default()
        },
        extension_path: "fixture-extension".into(),
        registration_cwd: cwd.path().into(),
    };
    service
        .attach_session(
            cwd.path(),
            root.path(),
            &BTreeMap::from([(
                MCP_DEFERRED_DISPOSE_TIMEOUT_ENV.to_owned(),
                "10000".to_owned(),
            )]),
            true,
            &[declaration],
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("the startup connect reached the blocking server");
    let started = Instant::now();
    let disposed = tokio::time::timeout(Duration::from_secs(1), service.dispose()).await;
    assert!(
        disposed.is_ok(),
        "dispose waited for an in-flight startup connect: {:?}",
        started.elapsed()
    );
    disposed.unwrap().unwrap();
    release.notify_one();
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
    registry.dispose().await.unwrap();
}
