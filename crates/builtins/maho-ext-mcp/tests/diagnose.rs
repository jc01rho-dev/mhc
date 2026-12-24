use crate::support;
use maho_ext_mcp::{
    config_schema::*,
    connection::*,
    errors::{McpError, McpErrorKind},
    health::with_mcp_session_expiry_retry,
    log::McpLogger,
    reconnect::McpReconnect,
};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
fn config() -> McpServerConfig {
    McpServerConfig {
        enabled: Some(true),
        transport: Some(Transport::Stdio),
        command: Some(support::node()),
        args: Some(vec![support::senpi(
            "packages/coding-agent/test/mcp/fixtures/stdio-server.ts",
        )]),
        ..Default::default()
    }
}
#[tokio::test]
async fn diagnostic_overflow_kills_the_child_even_when_the_other_stream_stays_open() {
    for stream in ["stdout", "stderr"] {
        let root = tempfile::tempdir().unwrap();
        let mut config = config();
        config.args = Some(vec![
            "-e".into(),
            format!(
                "process.{stream}.write('x'.repeat(16384));process.stdin.resume();setInterval(()=>{{}},100000);"
            ),
        ]);
        let logger = Arc::new(Mutex::new(
            McpLogger::new("overflow", root.path(), None).unwrap(),
        ));
        let error = tokio::time::timeout(
            Duration::from_secs(3),
            maho_ext_mcp::diagnose::diagnose_mcp_connect_failure(
                "overflow",
                &config,
                None,
                &McpError::new(McpErrorKind::Connect, "failed"),
                logger,
                &Default::default(),
            ),
        )
        .await
        .unwrap();
        assert!(error.message.contains(&"x".repeat(2048)));
        assert!(!error.message.contains("timed out"));
    }
}
#[tokio::test]
async fn stderr_diagnostics_are_redacted_and_retained() {
    let root = tempfile::tempdir().unwrap();
    let mut config = config();
    config.args.as_mut().unwrap().extend([
        "--fatal-missing-token".into(),
        "FOO_TOKEN=synthetic-secret".into(),
    ]);
    let connection = ServerConnection::new(
        "fatal",
        config,
        None,
        Arc::new(Mutex::new(
            McpLogger::new("fatal", root.path(), None).unwrap(),
        )),
    );
    let error = connection
        .connect()
        .await
        .err()
        .expect("fatal fixture fails");
    assert!(
        error
            .message
            .contains("FATAL: missing FOO_TOKEN=<redacted:")
    );
    assert!(!error.message.contains("synthetic-secret"));
    assert_eq!(
        connection.last_error().expect("last error").message,
        error.message
    );
    connection.dispose().await.unwrap();
}
#[tokio::test]
async fn missing_command_diagnostic_reports_spawn_environment() {
    let root = tempfile::tempdir().unwrap();
    let mut config = config();
    config.command = Some("definitely-not-a-real-mcp-command".into());
    config.cwd = Some(root.path().display().to_string());
    let connection = ServerConnection::new(
        "missing",
        config,
        Some(BTreeMap::from([(
            "PATH".into(),
            "/tmp/mcp-fixture-bin".into(),
        )])),
        Arc::new(Mutex::new(
            McpLogger::new("missing", root.path(), None).unwrap(),
        )),
    );
    let error = connection
        .connect()
        .await
        .err()
        .expect("missing command fails");
    assert!(
        error
            .message
            .contains("command not found: definitely-not-a-real-mcp-command")
    );
    assert!(error.message.contains("PATH: /tmp/mcp-fixture-bin"));
    assert!(error.message.contains(root.path().to_str().unwrap()));
    connection.dispose().await.unwrap();
}
#[tokio::test]
async fn second_session_expiry_suspends_after_exactly_one_renewal() {
    let root = tempfile::tempdir().unwrap();
    let connection = ServerConnection::new(
        "expiry",
        config(),
        None,
        Arc::new(Mutex::new(
            McpLogger::new("expiry", root.path(), None).unwrap(),
        )),
    );
    connection.connect().await.unwrap();
    let mut attempts = 0;
    let result = with_mcp_session_expiry_retry(&connection, || {
        attempts += 1;
        async {
            Err::<(), _>(McpError::new(
                McpErrorKind::SessionExpired,
                "MCP error -32001: session expired",
            ))
        }
    })
    .await;
    assert_eq!(attempts, 2);
    assert_eq!(result.unwrap_err().kind, McpErrorKind::SessionExpired);
    assert_eq!(connection.state(), ServerConnectionState::Suspended);
    assert_eq!(connection.generation(), 1);
    tokio::time::timeout(Duration::from_secs(5), connection.dispose())
        .await
        .unwrap()
        .unwrap();
}
/// senpi#4377: a server that dies on startup is started once more for its message only once per connection.
#[tokio::test]
async fn a_crashing_server_is_rerun_for_diagnostics_once_per_connection() {
    let root = tempfile::tempdir().unwrap();
    let starts = root.path().join("starts");
    let mut config = config();
    config.protocol = Some(ProtocolSetting::Legacy);
    // Exits silently once it has read the first request; on the rerun's closed stdin it names its start.
    config.args = Some(vec![
        "-e".into(),
        "const fs=require('node:fs');const starts=process.argv[1];fs.appendFileSync(starts,'x');process.stdin.once('data',()=>process.exit(1));process.stdin.once('end',()=>{console.error('died on start '+fs.readFileSync(starts,'utf8').length);process.exit(1);});".into(),
        starts.display().to_string(),
    ]);
    let connection = ServerConnection::new(
        "crashing",
        config,
        None,
        Arc::new(Mutex::new(
            McpLogger::new("crashing", root.path(), None).unwrap(),
        )),
    );
    let count = || std::fs::read_to_string(&starts).unwrap().len();
    let fail = || async {
        tokio::time::timeout(Duration::from_secs(10), connection.renew())
            .await
            .unwrap()
            .err()
            .expect("crashing server fails")
            .message
    };
    let first = fail().await;
    assert_eq!(count(), 2, "the launch and its diagnostic rerun");
    assert!(first.contains("died on start 2"), "{first}");
    assert_eq!(fail().await, first, "a repeated failure keeps the reason");
    assert_eq!(count(), 3, "a repeated failure reuses the diagnosis");
    connection.forget_diagnosis();
    let current = fail().await;
    assert_eq!(count(), 5, "a forgotten diagnosis reruns");
    assert!(current.contains("died on start 5"), "{current}");
    // Allowed once, so the failure of the manual attempt schedules no automatic one.
    let allowed = AtomicBool::new(true);
    let renewed = connection.clone();
    let reconnect = McpReconnect::configure(
        connection.clone(),
        Arc::new(move || {
            let connection = renewed.clone();
            Box::pin(async move { connection.renew().await.map(|_| ()) })
        }),
        Arc::new(move || allowed.swap(false, Ordering::SeqCst)),
        Arc::new(|| 0.0),
    );
    let manual = tokio::time::timeout(Duration::from_secs(10), reconnect.reconnect_now())
        .await
        .unwrap()
        .expect_err("crashing server fails")
        .message;
    assert!(manual.contains("died on start 7"), "{manual}");
    reconnect.dispose();
    connection.dispose().await.unwrap();
}
