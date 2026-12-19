//! `initialize` goes out without a startup probe or a settle wait, and a server that dies before
//! answering it is reported from its observed exit: the code it exited with and the end of what it
//! printed.
use maho_lsp::client::{ClientTimings, LspClient};
use maho_lsp::config::ResolvedServer;
use maho_lsp::rpc::{Connection, read_frame, write_frame};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::BufReader;
use tokio::sync::mpsc;

#[cfg(unix)]
fn shell_server(dir: &std::path::Path, name: &str, body: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("script");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path.display().to_string()
}

/// A stdio language server in `sh`: answers `initialize`, ignores notifications, and on any other
/// request prints `crash: request after initialize` to stderr and exits 7.
#[cfg(unix)]
const CRASHING_ON_REQUEST: &str = r#"answer() { printf 'Content-Length: %s\r\n\r\n%s' "${#1}" "$1"; }
while :; do
  length=
  while IFS= read -r line; do
    line=${line%"$(printf '\r')"}
    [ -z "$line" ] && break
    case $line in Content-Length:*) length=${line#Content-Length: } ;; esac
  done
  [ -n "$length" ] || exit 9
  body=$(dd bs=1 count="$length" 2>/dev/null)
  id=$(printf '%s' "$body" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  case $body in
    *'"method":"initialize"'*) answer "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{}}}" ;;
    *) echo 'crash: request after initialize' >&2; exit 7 ;;
  esac
done
"#;

/// Kills the process whose pid a script wrote to this file, so a stderr pipe it holds never
/// outlives the test.
#[cfg(unix)]
struct KillOnDrop(std::path::PathBuf);

#[cfg(unix)]
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Ok(pid) = std::fs::read_to_string(&self.0) {
            let _killed = std::process::Command::new("kill").arg(pid.trim()).status();
        }
    }
}

fn recording_server() -> (
    Arc<Connection>,
    mpsc::UnboundedReceiver<String>,
    tokio::task::JoinHandle<()>,
) {
    let (client_side, server_side) = tokio::io::duplex(1 << 16);
    let (client_read, client_write) = tokio::io::split(client_side);
    let (seen_tx, seen_rx) = mpsc::unbounded_channel::<String>();
    let server = tokio::spawn(async move {
        let (server_read, mut server_write) = tokio::io::split(server_side);
        let mut reader = BufReader::new(server_read);
        while let Ok(Some(body)) = read_frame(&mut reader).await {
            let message: Value = serde_json::from_slice(&body).expect("json");
            let method = message["method"].as_str().unwrap_or_default().to_owned();
            if let Some(id) = message.get("id") {
                let reply = json!({"jsonrpc": "2.0", "id": id, "result": {"capabilities": {}}});
                write_frame(&mut server_write, reply.to_string().as_bytes())
                    .await
                    .expect("reply");
            }
            let _sent = seen_tx.send(method);
        }
    });
    (
        Connection::start(client_read, client_write),
        seen_rx,
        server,
    )
}

fn client_over(connection: Arc<Connection>, timings: ClientTimings) -> LspClient {
    LspClient::with_connection(
        std::path::PathBuf::from("/workspace"),
        ResolvedServer::new("fake", &["fake"], &[".zig"]),
        timings,
        connection,
    )
}

// Spelled out without `..` on purpose: reintroducing an `initialize_settle` (or any other wait the
// client sleeps through) breaks this test at compile time.
#[test]
fn client_timings_are_the_three_bounds() {
    let timings = ClientTimings {
        startup_probe: Duration::from_millis(100),
        post_open: Duration::from_millis(1000),
        post_diagnostics: Duration::from_millis(500),
    };
    let default = ClientTimings::default();
    assert_eq!(timings.startup_probe, default.startup_probe);
    assert_eq!(timings.post_open, default.post_open);
    assert_eq!(timings.post_diagnostics, default.post_diagnostics);
    let immediate = ClientTimings::immediate();
    assert!(immediate.startup_probe.is_zero());
    assert!(immediate.post_open.is_zero());
    assert!(immediate.post_diagnostics.is_zero());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_dies_before_answering_initialize_is_reported_from_its_exit() {
    use maho_lsp::LspError;

    let dir = tempfile::tempdir().expect("tempdir");
    // 40 lines of 100 characters: more than the 10 stderr chunks a later request reports and
    // more than the 2000 characters a startup failure keeps.
    let program = shell_server(
        dir.path(),
        "dying-lsp.sh",
        "i=0\nwhile [ \"$i\" -lt 40 ]; do\n  printf 'line %02d %091d\\n' \"$i\" 0 >&2\n  i=$((i + 1))\ndone\nexit 3\n",
    );
    let client = LspClient::new(
        dir.path().to_path_buf(),
        ResolvedServer::new("dying", &[program.as_str()], &[".zig"]),
        ClientTimings {
            startup_probe: Duration::from_secs(10),
            ..ClientTimings::immediate()
        },
    );
    client
        .start()
        .await
        .expect("start reports only a spawn failure, not a server that already exited");
    let error = client
        .initialize()
        .await
        .expect_err("a server that exits while initializing");
    match &error {
        LspError::ProcessExited {
            server_id,
            exit_code,
            stderr_tail,
            ..
        } => {
            assert_eq!(server_id, "dying");
            assert_eq!(*exit_code, Some(3), "{error}");
            let tail = stderr_tail.as_deref().expect("stderr tail");
            assert_eq!(tail.chars().count(), 2000, "{tail}");
            assert!(tail.contains("line 39 "), "{tail}");
            assert!(tail.contains("line 25 "), "{tail}");
            assert!(!tail.contains("line 00 "), "{tail}");
        }
        other => panic!("expected ProcessExited, got {other:?}"),
    }
    assert!(!client.is_alive());
    client.stop().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_dies_answering_a_request_after_initialize_is_reported_from_its_exit() {
    use maho_lsp::LspError;

    let dir = tempfile::tempdir().expect("tempdir");
    let program = shell_server(dir.path(), "crashing-lsp.sh", CRASHING_ON_REQUEST);
    let client = LspClient::new(
        dir.path().to_path_buf(),
        ResolvedServer::new("crashing", &[program.as_str()], &[".zig"]),
        ClientTimings {
            startup_probe: Duration::from_secs(10),
            ..ClientTimings::immediate()
        },
    );
    client.start().await.expect("start");
    client.initialize().await.expect("initialize");
    let error = client
        .request("workspace/symbol", Some(json!({"query": ""})))
        .await
        .expect_err("a server that exits while answering");
    match &error {
        LspError::ProcessExited {
            exit_code,
            stderr_tail,
            ..
        } => {
            assert_eq!(*exit_code, Some(7), "{error}");
            assert!(
                stderr_tail
                    .as_deref()
                    .is_some_and(|tail| tail.contains("crash: request after initialize")),
                "{error}"
            );
        }
        other => panic!("expected ProcessExited, got {other:?}"),
    }
    assert!(!client.is_alive());
    client.stop().await;
}

// The background child keeps the server's stderr pipe open after the server exits: the exit is
// still observed, and reported with its code, within the one `startup_probe` budget.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exit_is_reported_while_a_child_still_holds_the_stderr_pipe() {
    use maho_lsp::LspError;

    let dir = tempfile::tempdir().expect("tempdir");
    let holder = KillOnDrop(dir.path().join("holder.pid"));
    let program = shell_server(
        dir.path(),
        "forking-lsp.sh",
        "tail -f /dev/null >/dev/null </dev/null &\necho $! > \"$(dirname \"$0\")/holder.pid\"\ndd bs=1 count=1 >/dev/null 2>&1\nexit 6\n",
    );
    let startup_probe = Duration::from_secs(3);
    let client = LspClient::new(
        dir.path().to_path_buf(),
        ResolvedServer::new("forking", &[program.as_str()], &[".zig"]),
        ClientTimings {
            startup_probe,
            ..ClientTimings::immediate()
        },
    );
    client.start().await.expect("start");
    let error = tokio::time::timeout(
        startup_probe * 3,
        client.request("workspace/symbol", Some(json!({"query": ""}))),
    )
    .await
    .expect("the exit is reported within the startup_probe budget")
    .expect_err("a server that exits while answering");
    match &error {
        LspError::ProcessExited { exit_code, .. } => assert_eq!(*exit_code, Some(6), "{error}"),
        other => panic!("expected ProcessExited, got {other:?}"),
    }
    assert!(!client.is_alive());
    client.stop().await;
    drop(holder);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initialize_sends_initialized_and_configuration_after_the_response() {
    let (connection, mut seen, server) = recording_server();
    let client = client_over(connection, ClientTimings::immediate());
    client.initialize().await.expect("initialize");
    let mut methods = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(method) = seen.recv().await {
            methods.push(method);
            if methods.len() == 3 {
                break;
            }
        }
    })
    .await
    .expect("the notifications follow the `initialize` response");
    assert_eq!(
        methods,
        [
            "initialize",
            "initialized",
            "workspace/didChangeConfiguration"
        ]
    );
    server.abort();
}
