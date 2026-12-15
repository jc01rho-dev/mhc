//! `mhc mcp <add|remove|list|login|logout>`: manage MCP servers from a shell (senpi `mcp/cli.ts`).
//!
//! Global servers live in `<agentDir>/mcp.json`; `-l`/`--local` selects `.omo/mcp.json` in the current
//! project instead — the same two files the engine loads, so a shell edit and an interactive `/mcp` edit
//! cannot disagree about where a server is declared.
//!
//! Exit codes follow upstream: `0` done, `1` refused (a misplaced `add` option, an absent `remove` target, a
//! `list` that found an invalid entry or a server that did not connect, a failed sign-in) — never a panic
//! and never a silent `0`.
use crate::{
    cli_args::{
        McpCliOptionKind, McpCliUsageError, ParsedMcpCliArgs, parse_mcp_cli_args,
        parse_mcp_cli_pairs,
    },
    config_edit::get_global_mcp_config_path,
};
use serde_json::json;
use std::{collections::BTreeMap, path::PathBuf};

pub const USAGE: &str = r#"Usage:
  mhc mcp add <server> [options] (--url <url> | -- <command> [args...])
  mhc mcp remove <server> [-l]
  mhc mcp list [--json]
  mhc mcp login <server> [-l] [--timeout <seconds>]
  mhc mcp logout <server> [-l]

Global servers live in <agentDir>/mcp.json; -l, --local uses .omo/mcp.json in the current project.

add options:
  --env KEY=VALUE                     Environment variable (repeatable, stdio only)
  --cwd <dir>                         Working directory (stdio only)
  --header KEY=VALUE                  HTTP header (repeatable, HTTP only)
  --bearer-token-env-var <NAME>       Send Authorization: Bearer $NAME
  --oauth-client-id <id>              Pre-registered OAuth client id
  --oauth-client-secret-env <NAME>    OAuth client secret read from $NAME
  --oauth-callback-port <port>        Fixed loopback callback port
  --oauth-client-name <name>          Client name sent on dynamic registration
  --oauth-client-registration <mode>  auto, dcr or cimd
  --exposure <mode>                   auto, direct, search or proxy
  --description <text>                What the server offers"#;

/// The project-relative config file `-l` selects (upstream `join(cwd, CONFIG_DIR_NAME, "mcp.json")`).
pub const PROJECT_MCP_CONFIG: &str = ".omo/mcp.json";

/// Printed after a usage mistake, so the failure names its own remedy (upstream `HELP_HINT`).
const HELP_HINT: &str = "Run \"mhc mcp help\" for usage.";

/// The `login` default when `--timeout` is absent (upstream `DEFAULT_LOGIN_TIMEOUT_SECONDS`).
pub const DEFAULT_LOGIN_TIMEOUT_SECONDS: f64 = 300.0;

const ADD_OPTIONS: &[(&str, McpCliOptionKind)] = &[
    ("local", McpCliOptionKind::Flag),
    ("url", McpCliOptionKind::Value),
    ("env", McpCliOptionKind::List),
    ("cwd", McpCliOptionKind::Value),
    ("header", McpCliOptionKind::List),
    ("bearer-token-env-var", McpCliOptionKind::Value),
    ("oauth-client-id", McpCliOptionKind::Value),
    ("oauth-client-secret", McpCliOptionKind::Value),
    ("oauth-client-secret-env", McpCliOptionKind::Value),
    ("oauth-callback-port", McpCliOptionKind::Value),
    ("oauth-client-name", McpCliOptionKind::Value),
    ("oauth-client-registration", McpCliOptionKind::Value),
    ("exposure", McpCliOptionKind::Value),
    ("description", McpCliOptionKind::Value),
];

/// Where the command's output and its environment come from, so a test drives the same paths as a shell
/// without a process (upstream `McpCliDeps`).
///
/// The two observers are owned `Arc`s, not borrows: the sign-in's `notify` callback has a `'static` type in
/// the interactive flow, so it has to carry its own handle to the output rather than borrow the caller.
pub struct McpCliDeps {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub env: BTreeMap<String, String>,
    pub project_trusted: bool,
    pub log: std::sync::Arc<dyn Fn(&str) + Send + Sync>,
    pub error: std::sync::Arc<dyn Fn(&str) + Send + Sync>,
}

/// Runs `mhc mcp ...` and resolves to the process exit code (upstream `runMcpCli`).
pub async fn run_mcp_cli(args: &[String], deps: &McpCliDeps) -> i32 {
    let (command, rest) = args
        .split_first()
        .map_or(("help", &[][..]), |(command, rest)| {
            (command.as_str(), rest)
        });
    let outcome = match command {
        "help" | "--help" | "-h" => {
            (deps.log)(USAGE);
            Ok(0)
        }
        "add" => add(rest, deps),
        "remove" => remove(rest, deps),
        "list" => crate::cli_list::run_cli_list(rest, deps).await,
        "login" => crate::cli_auth::login(rest, deps).await,
        "logout" => crate::cli_auth::logout(rest, deps).await,
        other => Err(McpCliUsageError(format!(
            "Unknown mcp command \"{other}\"."
        ))),
    };
    match outcome {
        Ok(code) => code,
        Err(error) => {
            // Only usage errors reach here; runtime refusals are reported where they happen without the hint.
            let message = format!("{error}");
            (deps.error)(&format!("{message}\n{HELP_HINT}"));
            1
        }
    }
}

/// The config file a parsed command reads or writes.
pub fn config_path(parsed: &ParsedMcpCliArgs, deps: &McpCliDeps) -> PathBuf {
    if parsed.flags.contains("local") {
        deps.cwd.join(PROJECT_MCP_CONFIG)
    } else {
        get_global_mcp_config_path(&deps.agent_dir)
    }
}

fn single_name(parsed: &ParsedMcpCliArgs, usage: &str) -> Result<String, McpCliUsageError> {
    match parsed.positionals.as_slice() {
        [name] => Ok(name.clone()),
        _ => Err(McpCliUsageError(format!("Usage: mhc mcp {usage}"))),
    }
}

fn add(args: &[String], deps: &McpCliDeps) -> Result<i32, McpCliUsageError> {
    let parsed = parse_mcp_cli_args(args, ADD_OPTIONS)?;
    let name = single_name(
        &parsed,
        "add <server> [options] (--url <url> | -- <command> [args...])",
    )?;
    // A literal secret would be written to a file in clear text; only the environment name is accepted.
    if parsed.values.contains_key("oauth-client-secret") {
        return Err(McpCliUsageError(
            "--oauth-client-secret is not supported; use --oauth-client-secret-env <NAME>.".into(),
        ));
    }
    let entry = build_entry(&parsed)?;
    let path = config_path(&parsed, deps);
    match crate::config_edit::add_mcp_server_entry(&path, &name, entry) {
        Ok(()) => {}
        Err(error) => {
            (deps.error)(&error.to_string());
            return Ok(1);
        }
    }
    (deps.log)(&format!(
        "Added MCP server \"{name}\" to {}.",
        path.display()
    ));
    Ok(0)
}

/// The declaration `add` writes (upstream `buildEntry`): exactly one endpoint, every other option kept, and
/// an option that only applies to the other endpoint refused rather than silently dropped.
pub fn build_entry(parsed: &ParsedMcpCliArgs) -> Result<serde_json::Value, McpCliUsageError> {
    let url = parsed.values.get("url");
    let command = parsed.rest.first();
    if url.is_some() == command.is_some() {
        return Err(McpCliUsageError(
            "Give either --url <url> or -- <command> [args...].".into(),
        ));
    }
    // Upstream checks stdio-only options first for a URL, http-only options first for a command.
    let stdio_only = ["env", "cwd"]
        .into_iter()
        .find(|option| parsed.lists.contains_key(*option) || parsed.values.contains_key(*option));
    let http_only = ["header"]
        .into_iter()
        .find(|option| parsed.lists.contains_key(*option));
    let misplaced = if url.is_none() { http_only } else { stdio_only };
    if let Some(option) = misplaced {
        return Err(McpCliUsageError(format!(
            "--{option} only applies to {}.",
            if url.is_none() {
                "HTTP servers (--url)"
            } else {
                "stdio servers"
            }
        )));
    }
    let mut entry = serde_json::Map::new();
    match url {
        Some(url) => {
            entry.insert("url".into(), json!(url));
            entry.insert(
                "headers".into(),
                pairs_json("header", parsed.lists.get("header"))?,
            );
        }
        None => {
            entry.insert("command".into(), json!(command));
            entry.insert("args".into(), json!(&parsed.rest[1..]));
            entry.insert("env".into(), pairs_json("env", parsed.lists.get("env"))?);
            entry.insert("cwd".into(), json!(parsed.values.get("cwd")));
        }
    }
    entry.insert(
        "bearerTokenEnv".into(),
        json!(parsed.values.get("bearer-token-env-var")),
    );
    entry.insert("exposure".into(), json!(parsed.values.get("exposure")));
    entry.insert(
        "description".into(),
        json!(parsed.values.get("description")),
    );
    entry.insert("oauth".into(), oauth_json(parsed)?);
    // `undefined` drops a slot, as upstream's `withoutUndefined`) — a `{"headers": null}` entry would be a
    // different declaration than the one the user typed.
    Ok(serde_json::Value::Object(
        entry
            .into_iter()
            .filter(|(_, value)| !value.is_null())
            .collect(),
    ))
}

fn pairs_json(
    option: &str,
    pairs: Option<&Vec<String>>,
) -> Result<serde_json::Value, McpCliUsageError> {
    Ok(match parse_mcp_cli_pairs(option, pairs)? {
        Some(pairs) => json!(pairs),
        None => serde_json::Value::Null,
    })
}

fn oauth_json(parsed: &ParsedMcpCliArgs) -> Result<serde_json::Value, McpCliUsageError> {
    let port = match parsed.values.get("oauth-callback-port") {
        Some(port) => Some(port.parse::<u16>().map_err(|_| {
            McpCliUsageError(format!(
                "--oauth-callback-port must be a port number, not \"{port}\"."
            ))
        })?),
        None => None,
    };
    // `values` holds `&String`, so match on `as_str()` to compare against the literals.
    let registration = match parsed
        .values
        .get("oauth-client-registration")
        .map(String::as_str)
    {
        Some(mode @ ("auto" | "dcr" | "cimd")) => Some(mode),
        Some(other) => {
            return Err(McpCliUsageError(format!(
                "--oauth-client-registration must be auto, dcr or cimd, not \"{other}\"."
            )));
        }
        None => None,
    };
    let mut oauth = serde_json::Map::new();
    // A reference object: the secret is read from the environment when a connection needs it, never stored.
    let secret = parsed
        .values
        .get("oauth-client-secret-env")
        .map(|name| json!({ "$env": name }));
    for (key, value) in [
        ("clientId", json!(parsed.values.get("oauth-client-id"))),
        ("clientSecret", secret.unwrap_or(serde_json::Value::Null)),
        ("callbackPort", json!(port)),
        ("clientName", json!(parsed.values.get("oauth-client-name"))),
        ("clientRegistration", json!(registration)),
    ] {
        if !value.is_null() {
            oauth.insert(key.into(), value);
        }
    }
    Ok(if oauth.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::Object(oauth)
    })
}

fn remove(args: &[String], deps: &McpCliDeps) -> Result<i32, McpCliUsageError> {
    let parsed = parse_mcp_cli_args(args, &[("local", McpCliOptionKind::Flag)])?;
    let name = single_name(&parsed, "remove <server> [-l]")?;
    let path = config_path(&parsed, deps);
    let removed = match crate::config_edit::remove_mcp_server_entry(&path, &name) {
        Ok(value) => value,
        Err(error) => {
            (deps.error)(&error.to_string());
            return Ok(1);
        }
    };
    if removed {
        (deps.log)(&format!(
            "Removed MCP server \"{name}\" from {}.",
            path.display()
        ));
        return Ok(0);
    }
    // Name where it actually is, so the next call is one flag away.
    let other = if parsed.flags.contains("local") {
        get_global_mcp_config_path(&deps.agent_dir)
    } else {
        deps.cwd.join(PROJECT_MCP_CONFIG)
    };
    let hint = if crate::config_edit::has_mcp_server_entry(&other, &name) {
        format!(
            " It is defined in {}; {} -l.",
            other.display(),
            if parsed.flags.contains("local") {
                "omit"
            } else {
                "add"
            }
        )
    } else {
        String::new()
    };
    (deps.error)(&format!(
        "MCP server \"{name}\" is not in {}.{hint}",
        path.display()
    ));
    Ok(1)
}
