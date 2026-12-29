use crate::support;
use maho_ext_mcp::{
    config_schema::*,
    connection::*,
    errors::{McpError, McpErrorKind},
    health::with_mcp_session_expiry_retry,
    host_registry::HostMcpRegistry,
    log::McpLogger,
    reconnect::McpReconnect,
    service::McpService,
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
/// Diagnoses a server that a wrapper starts and returns the message, once the server is gone. The
/// server connects to the test and, once the test accepted it, runs `connected`.
async fn diagnose_wrapped_server(connected: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let root = tempfile::tempdir().unwrap();
    let mut config = config();
    config.args = Some(vec![
        "-e".into(),
        "require('node:child_process').spawn(process.execPath,['-e',process.argv[1]],{stdio:'inherit'});"
            .into(),
        format!("require('node:net').connect({port},'127.0.0.1').once('data',()=>{{{connected}}});"),
    ]);
    let logger = Arc::new(Mutex::new(
        McpLogger::new("wrapped", root.path(), None).unwrap(),
    ));
    let cause = McpError::new(McpErrorKind::Connect, "failed");
    let reruns = Default::default();
    let diagnosis = maho_ext_mcp::diagnose::diagnose_mcp_connect_failure(
        "wrapped", &config, None, &cause, logger, &reruns,
    );
    // Accepted while the run is going: Windows and BSD may drop or fail a queued connection whose
    // peer was killed.
    let accepted = async {
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(30), listener.accept())
            .await
            .expect("the server never connected")
            .unwrap();
        socket.write_all(b"g").await.unwrap();
        socket
    };
    let (error, mut socket) = tokio::join!(diagnosis, accepted);
    // The server never writes to or closes its socket: that ends (EOF or reset) only with the server.
    let mut byte = [0; 1];
    let ended = tokio::time::timeout(Duration::from_secs(5), socket.read(&mut byte))
        .await
        .expect("the server outlived its diagnostic run");
    assert!(matches!(ended, Ok(0) | Err(_)));
    error.message
}
#[tokio::test]
async fn diagnostic_timeout_ends_the_server_behind_a_wrapper() {
    let message = diagnose_wrapped_server("").await;
    assert!(message.contains("timed out"), "{message}");
}
#[tokio::test]
async fn diagnostic_overflow_ends_the_server_behind_a_wrapper() {
    let message = diagnose_wrapped_server("process.stdout.write('x'.repeat(16384))").await;
    assert!(message.contains(&"x".repeat(2048)), "{message}");
    assert!(!message.contains("timed out"), "{message}");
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

/// senpi#4377: a server that crashes on the era probe is restarted without it; the next connect skips the probe too
/// instead of starting the server twice again. A person's reconnect probes afresh.
#[tokio::test]
async fn a_server_that_crashes_on_the_probe_is_probed_once_until_a_manual_reconnect() {
    let root = tempfile::tempdir().unwrap();
    let starts = root.path().join("starts");
    let mut config = config();
    config.args = Some(vec![
        "-e".into(),
        "require('node:fs').appendFileSync(process.argv[1],'x');process.stdin.once('data',()=>process.exit(1));process.stdin.once('end',()=>{console.error('boom');process.exit(1);});".into(),
        starts.display().to_string(),
    ]);
    let connection =
        ServerConnection::new("crashing", config, None, logger("crashing", root.path()));
    for expected in [3, 4] {
        tokio::time::timeout(Duration::from_secs(10), connection.renew())
            .await
            .unwrap()
            .err()
            .expect("crashing server fails");
        assert_eq!(marks(&starts), expected);
    }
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
    tokio::time::timeout(Duration::from_secs(10), reconnect.reconnect_now())
        .await
        .unwrap()
        .expect_err("crashing server fails");
    assert_eq!(
        marks(&starts),
        7,
        "the probe, the restart and the diagnosis"
    );
    reconnect.dispose();
    connection.dispose().await.unwrap();
}

/// Fails on its first request; on the diagnostic rerun (stdin closed before any request) it counts itself.
const RERUN_COUNTER: &str = "const fs=require('node:fs');process.stdin.once('data',()=>process.exit(1));process.stdin.once('end',()=>{fs.appendFileSync(process.argv[1],'x');console.error('boom');process.exit(1);});";

fn marks(path: &std::path::Path) -> usize {
    std::fs::read_to_string(path).map_or(0, |marks| marks.len())
}

fn logger(name: &str, root: &std::path::Path) -> Arc<Mutex<McpLogger>> {
    Arc::new(Mutex::new(McpLogger::new(name, root, None).unwrap()))
}

/// senpi#4377: one crash is a timeout or a closed connection, depending on how fast the machine is.
#[tokio::test]
async fn failures_that_are_worded_differently_share_one_diagnostic_rerun() {
    let root = tempfile::tempdir().unwrap();
    let reruns = root.path().join("reruns");
    let mut config = config();
    config.args = Some(vec![
        "-e".into(),
        RERUN_COUNTER.into(),
        reruns.display().to_string(),
    ]);
    let diagnoses = maho_ext_mcp::diagnose::McpDiagnosticReruns::default();
    for cause in [
        "timed out during connect after 1600ms",
        "MCP error -32000: Connection closed",
    ] {
        let error = tokio::time::timeout(
            Duration::from_secs(10),
            maho_ext_mcp::diagnose::diagnose_mcp_connect_failure(
                "causes",
                &config,
                None,
                &McpError::new(McpErrorKind::Connect, cause),
                logger("causes", root.path()),
                &diagnoses,
            ),
        )
        .await
        .unwrap();
        assert!(error.message.contains(cause), "{}", error.message);
        assert!(error.message.contains("boom"), "{}", error.message);
        assert_eq!(marks(&reruns), 1, "{cause}");
    }
}

/// senpi#4377: a successful connect forgets the diagnosis, so the next failure reruns the server.
#[tokio::test]
async fn a_successful_connect_allows_a_new_diagnosis() {
    let root = tempfile::tempdir().unwrap();
    let reruns = root.path().join("reruns");
    let healthy = root.path().join("healthy");
    let mut config = config();
    config.protocol = Some(ProtocolSetting::Legacy);
    config.args = Some(vec![
        "-e".into(),
        format!(
            "if(require('node:fs').existsSync(process.argv[2])){{{}}}else{{{RERUN_COUNTER}}}",
            support::legacy_template_server("[]")
        ),
        reruns.display().to_string(),
        healthy.display().to_string(),
    ]);
    let connection = ServerConnection::new("flaky", config, None, logger("flaky", root.path()));
    let renew = || async {
        tokio::time::timeout(Duration::from_secs(10), connection.renew())
            .await
            .unwrap()
    };
    assert!(renew().await.is_err());
    assert!(renew().await.is_err());
    assert_eq!(marks(&reruns), 1, "a repeated failure reuses the diagnosis");
    std::fs::write(&healthy, "").unwrap();
    renew().await.expect("healthy server connects");
    std::fs::remove_file(&healthy).unwrap();
    assert!(renew().await.is_err());
    assert_eq!(
        marks(&reruns),
        2,
        "a failure after a connect is diagnosed again"
    );
    tokio::time::timeout(Duration::from_secs(10), connection.dispose())
        .await
        .unwrap()
        .unwrap();
}

/// senpi#4377: an attempt that was superseded or disposed before it failed reports nothing, so it starts no rerun.
#[tokio::test]
async fn a_disposed_attempt_starts_no_diagnostic_rerun() {
    let root = tempfile::tempdir().unwrap();
    let starts = root.path().join("starts");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = config();
    config.protocol = Some(ProtocolSetting::Legacy);
    // Reports that it holds the first request and never answers it.
    config.args = Some(vec![
        "-e".into(),
        "require('node:fs').appendFileSync(process.argv[1],'x');process.stdin.once('data',()=>require('node:net').connect(Number(process.argv[2]),'127.0.0.1'));process.stdin.once('end',()=>process.exit(1));".into(),
        starts.display().to_string(),
        listener.local_addr().unwrap().port().to_string(),
    ]);
    let connection = ServerConnection::new("held", config, None, logger("held", root.path()));
    let pending = tokio::spawn(connection.connect());
    let _held = tokio::time::timeout(Duration::from_secs(10), listener.accept())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), connection.dispose())
        .await
        .unwrap()
        .unwrap();
    let error = tokio::time::timeout(Duration::from_secs(10), pending)
        .await
        .unwrap()
        .unwrap()
        .err()
        .expect("disposed attempt fails");
    assert!(error.message.contains("superseded"), "{}", error.message);
    assert_eq!(marks(&starts), 1, "the launch only");
}

async fn connect_fails(service: &McpService) -> bool {
    tokio::time::timeout(Duration::from_secs(20), service.connect_server("crashing"))
        .await
        .unwrap()
        .is_err()
}

/// senpi#4377: `/mcp test` and `/mcp reconnect` ask for the current reason, for a pooled server and a session's own.
#[tokio::test]
async fn test_and_reconnect_rerun_a_diagnosed_server() {
    for session_scoped in [false, true] {
        let root = tempfile::tempdir().unwrap();
        // Apart from the config's paths, so the pooled server is not bound to this directory.
        let cwd = tempfile::tempdir().unwrap();
        let reruns = root.path().join("reruns");
        let mut server = serde_json::json!({
            "command": support::node(),
            "args": ["-e", RERUN_COUNTER, reruns],
            "protocol": "legacy",
        });
        if session_scoped {
            server["env"] = serde_json::json!({"SESSION_MARK": "x"});
        }
        std::fs::write(
            root.path().join("mcp.json"),
            serde_json::json!({"mcpServers": {"crashing": server}}).to_string(),
        )
        .unwrap();
        let registry = Arc::new(HostMcpRegistry::default());
        let mut service = McpService::new(registry.clone(), 1);
        service
            .attach_session(cwd.path(), root.path(), &BTreeMap::new(), true, &[])
            .await
            .unwrap();
        assert_eq!(
            service.connections["crashing"].shared.is_none(),
            session_scoped
        );
        let limit = Duration::from_secs(20);
        assert!(connect_fails(&service).await);
        let settled = marks(&reruns);
        assert!(connect_fails(&service).await);
        assert_eq!(marks(&reruns), settled, "a plain attempt reuses it");

        assert!(
            tokio::time::timeout(limit, service.reconnect_server("crashing"))
                .await
                .unwrap()
                .is_err()
        );
        assert_eq!(marks(&reruns), settled + 1, "reconnect: {session_scoped}");

        // No automatic retry from here on: every attempt below is the call's own.
        if let Some(reconnect) = &service.connections["crashing"].reconnect {
            reconnect.dispose();
        }
        assert!(
            tokio::time::timeout(limit, service.test_server("crashing"))
                .await
                .unwrap()
                .is_err()
        );
        assert_eq!(marks(&reruns), settled + 2, "test: {session_scoped}");

        // A connection with neither a pool nor a reconnect manager still forgets on a manual reconnect.
        if session_scoped {
            service.connections.get_mut("crashing").unwrap().reconnect = None;
            tokio::time::timeout(limit, service.reconnect_server("crashing"))
                .await
                .unwrap()
                .unwrap();
            assert!(connect_fails(&service).await);
            assert_eq!(marks(&reruns), settled + 3, "bare reconnect");
        }
        service.dispose().await.unwrap();
        registry.dispose().await.unwrap();
    }
}
