use maho_cli::cli::host_command::*;

#[cfg(windows)]
#[tokio::test]
async fn windows_host_session_list_authenticates_and_returns_session_rows() {
    use maho_rpc::{host_lifecycle::win32_pipe, socket_transport};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("host.sock");
    let endpoint = path.to_str().unwrap();
    let key_path = socket_transport::socket_secret_path(endpoint).unwrap();
    let secret = socket_transport::create_socket_secret(std::path::Path::new(&key_path)).unwrap();
    let address =
        socket_transport::resolve_socket_transport_address(endpoint, "win32", Some(&secret[..]))
            .unwrap();
    let mut pipe = win32_pipe::create_first_instance(&address).unwrap();
    let (finish, finished) = tokio::sync::oneshot::channel();
    let serve = async {
        pipe.connect().await.unwrap();
        socket_transport::authenticate_socket(&mut pipe, &secret)
            .await
            .unwrap();
        let (read, mut write) = tokio::io::split(pipe);
        let mut lines = BufReader::new(read).lines();
        for (kind, data) in [
            (
                "list_sessions",
                json!({"sessions":[{"sessionId":"rpc-win-test"}]}),
            ),
            (
                "get_protocol_info",
                json!({"capabilities":["detach_connection"]}),
            ),
            ("detach_connection", json!({"deferred":[]})),
        ] {
            let request: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request["type"], kind);
            let response = json!({"type":"response","id":request["id"],"success":true,"data":data});
            write
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
        }
        // Leave the pipe open until the client has received and processed the detach ack.
        finished.await.unwrap();
    };
    let run = async {
        let result = tokio::process::Command::new(env!("CARGO_BIN_EXE_mhc"))
            .args(["host", "session", "list", "--socket", endpoint, "--json"])
            .env("HOME", dir.path())
            .env("USERPROFILE", dir.path())
            .env("OMO_CODING_AGENT_DIR", dir.path())
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        finish.send(()).unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let reply: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(reply["sessions"][0]["sessionId"], "rpc-win-test");
    };
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(run, serve);
    })
    .await
    .expect("Windows CLI completed the authenticated named-pipe round trip");
}

#[test]
fn drain_wait_accepts_numeric_forms_and_rejects_nonpositive_or_unsafe_values() {
    for (text, expected) in [
        (" 1e2 ", 100),
        ("0x20", 32),
        ("0o10", 8),
        ("0b11", 3),
        ("+3.0", 3),
        ("9007199254740991", 9_007_199_254_740_991),
    ] {
        let args = ["stop", "--drain", "--wait-ms", text].map(str::to_owned);
        assert_eq!(parse_host_args(&args).unwrap().wait_ms, Some(expected));
    }
    for text in ["0", "-1", "1.5", "0x+1", "9007199254740992", "Infinity"] {
        let args = ["stop", "--drain", "--wait-ms", text].map(str::to_owned);
        assert!(parse_host_args(&args).is_err(), "{text}");
    }
}

// senpi#6819: `--if-idle` is only for `stop --drain --instance <id>`.
#[test]
fn stop_if_idle_requires_drain_and_instance() {
    let refused = [
        vec!["stop", "--if-idle"],
        vec!["stop", "--drain", "--if-idle"],
        vec!["stop", "--instance", "g", "--if-idle"],
        vec!["ensure", "--drain", "--instance", "g", "--if-idle"],
        vec!["stop", "--drain", "--instance", "--if-idle"],
    ];
    for args in refused {
        let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
        assert!(parse_host_args(&args).is_err(), "{args:?}");
    }
    let args = ["stop", "--drain", "--instance", "g", "--if-idle"].map(str::to_owned);
    let parsed = parse_host_args(&args).unwrap();
    assert!(parsed.if_idle && parsed.drain && parsed.instance_id.as_deref() == Some("g"));
}

// senpi#7814: `host stop --immediate` is an owner's hard stop; it is refused with --drain and on other commands.
#[test]
fn stop_immediate_is_a_hard_stop_flag_only() {
    let immediate = ["stop", "--immediate"].map(str::to_owned);
    assert!(parse_host_args(&immediate).unwrap().immediate);
    assert!(!parse_host_args(&["stop".to_owned()]).unwrap().immediate);
    let drained = ["stop", "--drain", "--immediate"].map(str::to_owned);
    assert!(parse_host_args(&drained).is_err());
    let ensure = ["ensure", "--immediate"].map(str::to_owned);
    assert!(parse_host_args(&ensure).is_err());
}

#[test]
fn host_stop_cli_accepts_exponent_wait_and_rejects_zero() {
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("absent.sock");
    for (wait, code) in [("1e2", 3), ("0", 2)] {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_mhc"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", temp.path())
            .env("MAHO_CODING_AGENT_DIR", temp.path().join("agent"))
            .current_dir(temp.path())
            .args(["host", "stop", "--drain", "--wait-ms", wait, "--socket"])
            .arg(&socket);
        #[cfg(windows)]
        {
            command.env("USERPROFILE", temp.path());
            if let Some(root) = std::env::var_os("SystemRoot") {
                command.env("SystemRoot", root);
            }
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(code));
        if wait == "1e2" {
            let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(result["reason"], "unknown_owner");
        }
    }
}

#[test]
fn host_session_help_prints_its_own_usage() {
    // Given the sandbox.
    let temp = tempfile::tempdir().unwrap();
    for flag in ["--help", "-h"] {
        // When asking `host session` for help.
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_mhc"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", temp.path())
            .env("MAHO_CODING_AGENT_DIR", temp.path().join("agent"))
            .current_dir(temp.path())
            .args(["host", "session", flag]);
        #[cfg(windows)]
        {
            command.env("USERPROFILE", temp.path());
            if let Some(root) = std::env::var_os("SystemRoot") {
                command.env("SystemRoot", root);
            }
        }
        let output = command.output().unwrap();
        // Then it exits 0 with its usage under the mhc command name.
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{flag}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.starts_with("Usage: mhc host session"),
            "{flag}: {stdout}"
        );
    }
}

#[test]
fn launch_spec_rejects_unported_extensions_for_ensure_and_handoff() {
    let temp = tempfile::tempdir().unwrap();
    let spec = temp.path().join("spec.json");
    std::fs::write(temp.path().join("arbitrary.ts"), "export default () => {};").unwrap();
    std::fs::write(temp.path().join("pi-ast-grep.ts"), "").unwrap();
    for subcommand in ["ensure", "handoff"] {
        std::fs::write(
            &spec,
            r#"{"spec_version":1,"core":{"session_runtime":"worker","multi_session":true,"extensions":["arbitrary.ts"]}}"#,
        )
        .unwrap();
        let args = [subcommand, "--launch-spec", spec.to_str().unwrap()].map(str::to_owned);
        let parsed = parse_host_args(&args).unwrap();
        let result =
            maho_cli::cli::host_request::build_host_request(&parsed, "unused.sock", temp.path());
        let Err(error) = result else {
            panic!("an unported extension must not start a host");
        };
        assert_eq!(error.exit_code(), 1);
        assert_eq!(error.payload()["reason"], "host_error");

        std::fs::write(
            &spec,
            r#"{"spec_version":1,"core":{"session_runtime":"worker","multi_session":true,"extensions":["pi-ast-grep.ts"]}}"#,
        )
        .unwrap();
        assert!(
            maho_cli::cli::host_request::build_host_request(&parsed, "unused.sock", temp.path())
                .is_ok()
        );
    }
}

#[test]
fn host_options_parse_and_last_policy_wins() {
    let args = [
        "ensure",
        "--json",
        "--policy",
        "never",
        "--socket",
        "--literal",
        "--force",
    ]
    .map(str::to_owned);
    let parsed = parse_host_args(&args).unwrap();
    assert_eq!(parsed.subcommand, HostSubcommand::Ensure);
    assert_eq!(parsed.policy, "never");
    assert_eq!(parsed.socket.as_deref(), Some("--literal"));
    assert!(parsed.force);
}
#[test]
fn host_missing_or_invalid_policy_is_error() {
    assert!(parse_host_args(&[]).is_err());
    assert!(
        parse_host_args(&[
            "ensure".to_owned(),
            "--policy".to_owned(),
            "invalid".to_owned()
        ])
        .is_err()
    );
}
// senpi v2026.10.27-2 host-command-args.ts: presenter flags (ensure/handoff only) and --rpc-key-root.
#[test]
fn presenter_flags_parse_only_for_ensure_and_handoff() {
    for sub in ["ensure", "handoff"] {
        let args = [
            sub,
            "--mcp-presenter-fd",
            "4",
            "--mcp-presenter-enforcement",
        ]
        .map(str::to_owned);
        let parsed = parse_host_args(&args).unwrap();
        assert_eq!(parsed.presenter_bootstrap_fd, Some(4));
        assert!(parsed.mcp_presenter_enforcement);
    }
    assert!(
        parse_host_args(&["status", "--mcp-presenter-enforcement"].map(str::to_owned)).is_err()
    );
    assert!(parse_host_args(&["ensure", "--mcp-presenter-fd", "3"].map(str::to_owned)).is_err());
    let parsed = parse_host_args(&["ensure".to_owned()]).unwrap();
    assert_eq!(parsed.presenter_bootstrap_fd, None);
    assert!(!parsed.mcp_presenter_enforcement);
}
#[test]
fn rpc_key_root_resolves_to_an_absolute_path_on_every_subcommand() {
    let parsed = parse_host_args(&["status", "--rpc-key-root", "keys"].map(str::to_owned)).unwrap();
    let root = parsed.key_root.expect("key root");
    assert!(std::path::Path::new(&root).is_absolute());
    assert!(root.ends_with("keys"));
    assert!(parse_host_args(&["status", "--rpc-key-root", "--json"].map(str::to_owned)).is_err());
    assert!(
        parse_host_args(&["status".to_owned()])
            .unwrap()
            .key_root
            .is_none()
    );
}
// senpi `runHostCommand`: request options ride the runner instead of being refused.
#[test]
fn request_options_carry_the_key_root_and_enforcement_to_the_runner() {
    let plain = parse_host_args(&["ensure".to_owned()]).unwrap();
    let options = maho_cli::cli::host_request::request_options(&plain);
    assert!(options.key_root.is_none() && !options.mcp_presenter_enforcement);
    assert!(options.presenter_bootstrap.is_none());
    let named = parse_host_args(
        &[
            "ensure",
            "--mcp-presenter-enforcement",
            "--rpc-key-root",
            "keys",
        ]
        .map(str::to_owned),
    )
    .unwrap();
    let options = maho_cli::cli::host_request::request_options(&named);
    assert!(options.mcp_presenter_enforcement);
    let root = options.key_root.expect("key root");
    assert!(root.is_absolute() && root.ends_with("keys"));
}
