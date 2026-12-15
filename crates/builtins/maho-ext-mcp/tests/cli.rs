//! `mhc mcp add|remove|list|login|logout` (senpi `test/mcp/cli.test.ts`): the shell command's exit codes and
//! file writes are a contract shared with the interactive `/mcp` command, so they are asserted through
//! `run_mcp_cli` and, once, through a real config file on disk.
//!
//! The `list` cases use a real stdio server (`node -e`) rather than a stub service: whether an enabled
//! server connects is exactly what the exit code reports, and a stubbed connection could not fail.

use crate::support;
use maho_ext_mcp::cli::{McpCliDeps, run_mcp_cli};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Mutex,
};

#[derive(Default)]
struct Recording {
    stdout: Mutex<Vec<String>>,
    stderr: Mutex<Vec<String>>,
}

impl Recording {
    fn lines(this: &std::sync::Arc<Self>, which: Which) -> Vec<String> {
        match which {
            Which::Stdout => this.stdout.lock().unwrap().clone(),
            Which::Stderr => this.stderr.lock().unwrap().clone(),
        }
    }
}

#[derive(Clone, Copy)]
enum Which {
    Stdout,
    Stderr,
}

struct Cli {
    cwd: PathBuf,
    agent_dir: PathBuf,
    out: std::sync::Arc<Recording>,
}

impl Cli {
    /// A temp root whose `agent_dir` is the global config's home and whose `cwd` is the project.
    fn new(root: &Path) -> Self {
        let agent_dir = root.join("agent");
        let cwd = root.join("proj");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        Self {
            cwd,
            agent_dir,
            out: Default::default(),
        }
    }

    fn write_global(&self, servers: serde_json::Value) {
        std::fs::write(
            self.agent_dir.join("mcp.json"),
            serde_json::json!({"mcpServers": servers}).to_string(),
        )
        .unwrap();
    }

    fn global_servers(&self) -> serde_json::Value {
        let raw: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(self.agent_dir.join("mcp.json")).unwrap(),
        )
        .unwrap();
        raw.get("mcpServers").cloned().unwrap_or_default()
    }

    async fn run(&self, args: &[&str]) -> i32 {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let out = self.out.clone();
        let log_out = out.clone();
        let log = move |line: &str| log_out.stdout.lock().unwrap().push(line.to_owned());
        let error = move |line: &str| out.stderr.lock().unwrap().push(line.to_owned());
        let deps = McpCliDeps {
            cwd: self.cwd.clone(),
            agent_dir: self.agent_dir.clone(),
            env: BTreeMap::from([("PATH".to_owned(), std::env::var("PATH").unwrap_or_default())]),
            project_trusted: false,
            log: std::sync::Arc::new(log),
            error: std::sync::Arc::new(error),
        };
        run_mcp_cli(&args, &deps).await
    }
}

/// A minimal legacy stdio server (the repo's own fixture): answers `initialize`, `tools/list` with `tools`
/// empty, and refuses `server/discover` so the era probe stays legacy.
fn stdio_server_command() -> Vec<String> {
    vec![
        support::node(),
        "-e".into(),
        support::legacy_template_server("[]"),
    ]
}

fn missing_server_command() -> Vec<String> {
    vec!["/nonexistent/mhc-mcp-missing-server".into()]
}

// A runtime refusal (an existing name) does not carry the usage hint.
#[tokio::test]
async fn an_existing_name_refusal_does_not_print_the_help_hint() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());
    cli.write_global(serde_json::json!({"fx": {"command": "/bin/true"}}));

    assert_eq!(cli.run(&["add", "fx", "--", "/bin/true"]).await, 1);
    let stderr = Recording::lines(&cli.out, Which::Stderr).join("\n");
    assert!(stderr.contains("already exists"), "{stderr}");
    assert!(!stderr.contains("mhc mcp help"), "{stderr}");
}

// senpi cli.test.ts "adds a stdio server once and refuses the same name again without touching the file":
// the first `add` writes the declaration, and a repeat refuses *and leaves the file byte-identical*.
#[tokio::test]
async fn add_writes_a_stdio_entry_and_a_second_add_of_the_name_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());

    assert_eq!(
        cli.run(&["add", "fs", "--", "node", "s.js", "--flag"])
            .await,
        0
    );
    let written = std::fs::read_to_string(cli.agent_dir.join("mcp.json")).unwrap();
    assert_eq!(
        cli.global_servers()["fs"],
        serde_json::json!({"command": "node", "args": ["s.js", "--flag"]})
    );

    assert_eq!(cli.run(&["add", "fs", "--", "node", "other.js"]).await, 1);
    assert_eq!(
        std::fs::read_to_string(cli.agent_dir.join("mcp.json")).unwrap(),
        written,
        "a refused add must not rewrite the file"
    );
    let stderr = Recording::lines(&cli.out, Which::Stderr);
    assert!(
        stderr[0].contains("already exists"),
        "the refusal names the collision: {stderr:?}"
    );
}

// senpi cli.test.ts "writes every --oauth-* flag to the entry and the loader reads it back": the secret is
// stored as an `$env` reference object, and the loader resolves the same entry to an enabled server.
#[tokio::test]
async fn add_keeps_every_oauth_flag_and_the_loader_reads_it_back() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());

    let code = cli
        .run(&[
            "add",
            "docs",
            "--url",
            "https://docs.example/mcp",
            "--oauth-client-id",
            "client-1",
            "--oauth-client-secret-env",
            "DOCS_SECRET",
            "--oauth-callback-port",
            "8765",
            "--oauth-client-name",
            "Claude Code",
            "--oauth-client-registration",
            "dcr",
        ])
        .await;

    assert_eq!(code, 0, "{:?}", Recording::lines(&cli.out, Which::Stderr));
    assert_eq!(
        cli.global_servers()["docs"],
        serde_json::json!({
            "url": "https://docs.example/mcp",
            "oauth": {
                "clientId": "client-1",
                "clientSecret": {"$env": "DOCS_SECRET"},
                "callbackPort": 8765,
                "clientName": "Claude Code",
                "clientRegistration": "dcr",
            },
        })
    );
    let env = BTreeMap::from([("DOCS_SECRET".to_owned(), "s3cret".to_owned())]);
    let loaded =
        maho_ext_mcp::config::load_mcp_config(maho_ext_mcp::config_schema::LoadMcpConfigOptions {
            cwd: &cli.cwd,
            agent_dir: &cli.agent_dir,
            env: &env,
            project_trusted: false,
            home_dir: None,
            claude_config_dir: None,
        })
        .unwrap();
    let server = &loaded.servers["docs"];
    assert_eq!(
        server.state,
        maho_ext_api::mcp_wire::McpServerState::Enabled
    );
    let oauth = server.config.as_ref().unwrap().oauth.as_ref().unwrap();
    assert_eq!(oauth.client_id.as_deref(), Some("client-1"));
    assert_eq!(oauth.callback_port, Some(8765));
    assert_eq!(
        oauth.client_registration,
        Some(maho_ext_mcp::config_schema::ClientRegistration::Dcr)
    );
}

// senpi cli.test.ts "refuses a literal client secret and writes nothing": a secret in argv would land in the
// file in clear text, so it is a usage error and no file appears.
#[tokio::test]
async fn a_literal_client_secret_is_refused_and_nothing_is_written() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());

    let code = cli
        .run(&[
            "add",
            "x",
            "--url",
            "https://x.example/mcp",
            "--oauth-client-secret",
            "s",
        ])
        .await;

    assert_eq!(code, 1);
    assert!(!cli.agent_dir.join("mcp.json").exists());
    assert!(
        Recording::lines(&cli.out, Which::Stderr)[0].contains("--oauth-client-secret-env"),
        "the refusal names the supported option"
    );
}

// Upstream `buildEntry`: exactly one endpoint, and an option that only applies to the other one is refused
// rather than dropped. `--header` on a command and `--env` on a URL are the two directions.
#[tokio::test]
async fn a_misplaced_endpoint_option_is_refused_in_both_directions() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());

    assert_eq!(
        cli.run(&["add", "a", "--", "node", "--header", "X=1"])
            .await,
        0,
        "a stdio server's own flags pass through after --"
    );
    assert_eq!(
        cli.run(&["add", "b", "--url", "https://b.example/mcp", "--env", "A=1"])
            .await,
        1
    );
    assert!(
        Recording::lines(&cli.out, Which::Stderr)[0].contains("only applies to stdio servers"),
        "{:?}",
        Recording::lines(&cli.out, Which::Stderr)
    );
    assert_eq!(
        cli.run(&["add", "c", "--header", "X=1", "--", "node"])
            .await,
        1
    );
    assert!(
        Recording::lines(&cli.out, Which::Stderr)
            .last()
            .unwrap()
            .contains("only applies to HTTP servers"),
    );
    // Neither endpoint, and both endpoints, are refused.
    assert_eq!(cli.run(&["add", "d"]).await, 1);
    assert_eq!(
        cli.run(&["add", "e", "--url", "https://e.example/mcp", "--", "node"])
            .await,
        1
    );
}

// senpi cli.test.ts "exits 1 when removing a server that is not configured".
#[tokio::test]
async fn removing_an_absent_server_exits_1() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());

    assert_eq!(cli.run(&["remove", "nope"]).await, 1);
    assert!(
        Recording::lines(&cli.out, Which::Stderr)[0].contains("is not in"),
        "the refusal names the file it searched"
    );
}

// Removing from a file whose `mcpServers` is not an object reports the parse/validation error instead of
// "server absent".
#[tokio::test]
async fn remove_reports_a_non_object_mcp_servers() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());
    std::fs::write(
        cli.agent_dir.join("mcp.json"),
        serde_json::json!({"mcpServers": 7}).to_string(),
    )
    .unwrap();

    assert_eq!(cli.run(&["remove", "fx"]).await, 1);
    assert!(
        Recording::lines(&cli.out, Which::Stderr)
            .iter()
            .any(|line| line.contains("mcpServers must be an object")),
    );
}

// Upstream `remove`: the file the server is *not* in is named, so the next call is one flag away.
#[tokio::test]
async fn removing_from_the_wrong_file_points_at_the_right_one() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());
    cli.write_global(serde_json::json!({"fx": {"command": "/bin/true"}}));

    assert_eq!(cli.run(&["remove", "fx", "-l"]).await, 1);
    let stderr = Recording::lines(&cli.out, Which::Stderr)[0].clone();
    assert!(stderr.contains("It is defined in"), "{stderr}");
    assert!(stderr.contains("omit -l"), "{stderr}");

    // And the global removal works, leaving no entry behind.
    assert_eq!(cli.run(&["remove", "fx"]).await, 0);
    assert_eq!(cli.global_servers(), serde_json::json!({}));
}

// An edit must not reformat or drop a sibling entry, including one this build cannot resolve: the shell
// command's file is the user's, not the command's.
#[tokio::test]
async fn an_edit_keeps_a_sibling_entry_it_does_not_understand() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());
    std::fs::write(
        cli.agent_dir.join("mcp.json"),
        serde_json::json!({
            "mcpServers": {"other": {"command": "/bin/true", "unknownKey": {"nested": true}}},
            "unknownTopLevel": 7,
        })
        .to_string(),
    )
    .unwrap();

    assert_eq!(cli.run(&["add", "fx", "--", "/bin/true"]).await, 0);

    let raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(cli.agent_dir.join("mcp.json")).unwrap())
            .unwrap();
    assert_eq!(raw["unknownTopLevel"], serde_json::json!(7));
    assert_eq!(
        raw["mcpServers"]["other"]["unknownKey"],
        serde_json::json!({"nested": true})
    );
    assert_eq!(
        raw["mcpServers"]["fx"]["command"],
        serde_json::json!("/bin/true")
    );
}

// senpi cli.test.ts "exits 0 from list when every enabled server connects" and the `--json` shape.
#[tokio::test]
async fn list_connects_an_enabled_server_and_reports_the_json_shape() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());
    let command = stdio_server_command();
    cli.write_global(serde_json::json!({"ok": {"command": command[0], "args": &command[1..]}}));

    let code = cli.run(&["list", "--json"]).await;

    let line = Recording::lines(&cli.out, Which::Stdout).join("\n");
    let report: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        report["servers"][0],
        serde_json::json!({
            "name": "ok",
            "source": "global",
            "enabled": true,
            "state": "connected",
            "transport": "stdio",
            "tools": 0,
            "error": null,
        })
    );
    assert_eq!(report["errors"], serde_json::json!([]));
    assert_eq!(code, 0, "{line}");
}

// senpi cli.test.ts "prints the list document and exits 1 ... when a server fails to connect".
#[tokio::test]
async fn list_exits_1_when_an_enabled_server_does_not_connect() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());
    let command = stdio_server_command();
    let missing = missing_server_command();
    cli.write_global(serde_json::json!({
        "ok": {"command": command[0], "args": &command[1..]},
        // A short connect bound keeps the case fast: what is asserted is the exit code and the error, not the wait.
        "broken": {"command": missing[0], "connectTimeoutMs": 2000, "startupTimeoutMs": 100},
    }));

    let code = cli.run(&["list", "--json"]).await;

    let line = Recording::lines(&cli.out, Which::Stdout).join("\n");
    let report: serde_json::Value = serde_json::from_str(&line).unwrap();
    let broken = report["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == serde_json::json!("broken"))
        .unwrap();
    assert_eq!(broken["enabled"], serde_json::json!(true));
    assert_ne!(
        broken["state"],
        serde_json::json!("connected"),
        "a failed connection is not reported as connected: {broken}"
    );
    assert!(
        broken["error"].is_string(),
        "a failed connection reports why: {broken}"
    );
    assert_eq!(code, 1);
}

// A broken mcp.json makes `list` (plain) exit 1, not 0.
#[tokio::test]
async fn list_exits_1_on_a_config_load_failure_in_plain_mode() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());
    std::fs::write(cli.agent_dir.join("mcp.json"), "{not json").unwrap();

    assert_eq!(cli.run(&["list"]).await, 1);
}

// A disabled server is never started, so `list` stays cheap and truthful about it.
#[tokio::test]
async fn list_reports_a_disabled_server_without_connecting_it() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());
    let missing = missing_server_command();
    cli.write_global(serde_json::json!({"off": {"command": missing[0], "enabled": false}}));

    let code = cli.run(&["list"]).await;

    assert_eq!(
        Recording::lines(&cli.out, Which::Stdout),
        vec!["off disabled source=global".to_owned()]
    );
    assert_eq!(code, 0);
}

// A flag never consumes an inline value: `--json=false` is a usage mistake, not "flag on".
#[tokio::test]
async fn a_flag_rejects_an_inline_value() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());

    assert_eq!(cli.run(&["list", "--json=false"]).await, 1);
    assert!(
        Recording::lines(&cli.out, Which::Stderr)
            .iter()
            .any(|line| line.contains("takes no value")),
    );
}

// Upstream: `list` takes `--json` and nothing else.
#[tokio::test]
async fn list_refuses_a_positional_argument() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());

    assert_eq!(cli.run(&["list", "extra"]).await, 1);
}

// Upstream `runMcpCli`: an empty argv prints the usage, and an unknown subcommand names itself plus the hint.
#[tokio::test]
async fn the_usage_is_printed_for_help_and_an_unknown_subcommand_is_named() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());

    assert_eq!(cli.run(&[]).await, 0);
    let usage = Recording::lines(&cli.out, Which::Stdout).join("\n");
    for command in ["add", "remove", "list", "login", "logout"] {
        assert!(usage.contains(&format!("mhc mcp {command}")), "{usage}");
    }

    assert_eq!(cli.run(&["bogus"]).await, 1);
    let stderr = Recording::lines(&cli.out, Which::Stderr)[0].clone();
    assert!(
        stderr.contains("Unknown mcp command \"bogus\"."),
        "{stderr}"
    );
    assert!(
        stderr.contains("mhc mcp help"),
        "the usage hint follows: {stderr}"
    );
}

// `login`/`logout` refuse an unknown server, and `-l` refuses a server that is not in the project.
#[tokio::test]
async fn login_and_logout_refuse_an_unknown_or_misplaced_server() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());
    cli.write_global(serde_json::json!({"srv": {"url": "https://srv.example/mcp"}}));

    assert_eq!(cli.run(&["login", "nope"]).await, 1);
    assert!(
        Recording::lines(&cli.out, Which::Stderr)
            .iter()
            .any(|line| line.contains("Unknown MCP server: nope")),
        "{:?}",
        Recording::lines(&cli.out, Which::Stderr)
    );
    assert_eq!(cli.run(&["logout", "srv", "-l"]).await, 1);
    assert!(
        Recording::lines(&cli.out, Which::Stderr)
            .iter()
            .any(|line| line.contains("not in the project; omit -l")),
        "{:?}",
        Recording::lines(&cli.out, Which::Stderr)
    );
}

// `--timeout 1e20` (beyond u64::MAX seconds) must not panic: it is a usage error.
#[tokio::test]
async fn login_rejects_an_out_of_range_timeout_without_panicking() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());
    cli.write_global(serde_json::json!({
        "srv": {"url": "https://srv.example/mcp"},
    }));

    assert_eq!(cli.run(&["login", "srv", "--timeout", "1e20"]).await, 1);
    assert!(
        Recording::lines(&cli.out, Which::Stderr)
            .iter()
            .any(|line| line.contains("positive number of seconds")),
    );
}

// Upstream `login`: `--timeout` must be a positive number, and a server without a url has nothing to sign in to.
#[tokio::test]
async fn login_validates_its_timeout_and_the_server_endpoint() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::new(root.path());
    cli.write_global(serde_json::json!({
        "srv": {"url": "https://srv.example/mcp"},
        "local": {"command": "/bin/true"},
    }));

    assert_eq!(cli.run(&["login", "srv", "--timeout", "0"]).await, 1);
    assert!(
        Recording::lines(&cli.out, Which::Stderr)
            .iter()
            .any(|line| line.contains("positive number of seconds")),
    );
    assert_eq!(cli.run(&["login", "local"]).await, 1);
    assert!(
        Recording::lines(&cli.out, Which::Stderr)
            .iter()
            .any(|line| line.contains("declares no url")),
    );
}
