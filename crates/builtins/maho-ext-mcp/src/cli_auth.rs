//! `mhc mcp login|logout <server>`: the shell spelling of an interactive `/mcp auth` (senpi `mcp/cli.ts`
//! `runMcpLogin`/`runMcpLogout`).
//!
//! Both read the server's declaration from the same two config files the engine loads, so the CLI signs in
//! to exactly the server a session would use. `login` runs the engine's own sign-in flow with a terminal's
//! `has_ui`, a real browser, and the CLI's own `--timeout` bound — nothing will be pressed later, so the
//! wait must end on its own.
use crate::{
    auth::{
        challenge_login::system_browser_opener,
        commands_auth::{AuthCommandDeps, run_auth, run_logout},
        oauth_provider::McpOAuthProvider,
        token_store::McpTokenStore,
    },
    cli::McpCliDeps,
    cli_args::{McpCliOptionKind, McpCliUsageError, ParsedMcpCliArgs, parse_mcp_cli_args},
    config::load_mcp_config,
    config_schema::{LoadMcpConfigOptions, McpServerSource},
};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

const AUTH_OPTIONS: &[(&str, McpCliOptionKind)] = &[
    ("local", McpCliOptionKind::Flag),
    ("timeout", McpCliOptionKind::Value),
];

/// The declaration `login`/`logout` signs in to, or a refusal naming where it was looked for.
fn resolve(
    name: &str,
    parsed: &ParsedMcpCliArgs,
    deps: &McpCliDeps,
) -> Result<crate::config_schema::McpServerConfig, McpCliUsageError> {
    let env = deps.env.clone();
    let config = load_mcp_config(LoadMcpConfigOptions {
        cwd: &deps.cwd,
        agent_dir: &deps.agent_dir,
        env: &env,
        project_trusted: deps.project_trusted,
        home_dir: None,
        claude_config_dir: None,
    })
    .map_err(|error| McpCliUsageError(error.to_string()))?;
    let Some(server) = config.servers.get(name) else {
        return Err(McpCliUsageError(format!("Unknown MCP server: {name}")));
    };
    // A declaration that never connects (invalid, disabled, untrusted) has no usable endpoint to sign in to.
    let Some(server_config) = server.config.clone() else {
        return Err(McpCliUsageError(format!("Unknown MCP server: {name}")));
    };
    // `-l` names the project file: a server that only exists globally is refused rather than signing in to
    // something the user did not name.
    if parsed.flags.contains("local") && server.source != McpServerSource::Project {
        return Err(McpCliUsageError(format!(
            "MCP server \"{name}\" is defined in {}, not in the project; omit -l.",
            server.source_path.display()
        )));
    }
    Ok(server_config)
}

pub async fn login(args: &[String], deps: &McpCliDeps) -> Result<i32, McpCliUsageError> {
    let parsed = parse_mcp_cli_args(args, AUTH_OPTIONS)?;
    let name = match parsed.positionals.as_slice() {
        [name] => name.clone(),
        _ => {
            return Err(McpCliUsageError(
                "Usage: mhc mcp login <server> [-l] [--timeout <seconds>]".into(),
            ));
        }
    };
    let timeout_seconds = match parsed.values.get("timeout") {
        Some(raw) => raw.parse::<f64>().map_err(|_| {
            McpCliUsageError(format!(
                "--timeout must be a number of seconds, not \"{raw}\"."
            ))
        })?,
        None => crate::cli::DEFAULT_LOGIN_TIMEOUT_SECONDS,
    };
    if !timeout_seconds.is_finite() || timeout_seconds <= 0.0 {
        return Err(McpCliUsageError(
            "--timeout must be a positive number of seconds.".into(),
        ));
    }
    let timeout = Duration::try_from_secs_f64(timeout_seconds)
        .map_err(|_| McpCliUsageError("--timeout must be a positive number of seconds.".into()))?;
    let config = resolve(&name, &parsed, deps)?;
    if config.url.as_deref().unwrap_or_default().is_empty() {
        return Err(McpCliUsageError(format!(
            "MCP server \"{name}\" declares no url; OAuth applies to HTTP servers only."
        )));
    }
    let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let notify_failed = failed.clone();
    // `McpAuthNotify` is a `'static` callback (the interactive flow outlives this call), so it carries
    // its own handles to the output rather than borrowing `deps`.
    let notify_log = deps.log.clone();
    let notify_error = deps.error.clone();
    let notify: crate::auth::commands_auth::McpAuthNotify =
        Arc::new(move |message, kind| match kind {
            maho_ext_api::NotificationType::Error => {
                notify_failed.store(true, std::sync::atomic::Ordering::Release);
                (notify_error)(message);
            }
            maho_ext_api::NotificationType::Warning => (notify_error)(message),
            _ => (notify_log)(message),
        });
    let no_reconnect: crate::auth::commands_auth::McpAuthReconnect =
        Arc::new(|| Box::pin(async {}));
    // Bound to a `let`: `run_auth` borrows these deps for the whole flow, and the temporary would be
    // dropped at the end of the statement, before the `timeout` that awaits the future.
    let auth_deps = AuthCommandDeps {
        server_name: name.clone(),
        config,
        agent_dir: deps.agent_dir.clone(),
        // A shell is a terminal: the browser and loopback flow is the interactive one.
        has_ui: true,
        notify,
        callback_url: None,
        open_browser: Some(system_browser_opener()),
        on_reconnect: no_reconnect,
        pending: Arc::new(std::sync::Mutex::new(BTreeMap::new())),
        interactive_guard: None,
        client: maho_ai::utils::http_client::client(),
    };
    let sign_in = run_auth(&auth_deps);
    // The flow waits for a browser redirect that may never come; the bound is the CLI's own.
    let bounded = tokio::time::timeout(timeout, sign_in).await;
    match bounded {
        Err(_) => {
            (deps.error)(&format!(
                "MCP server {name} sign-in timed out after {timeout_seconds}s."
            ));
            Ok(1)
        }
        Ok(Err(error)) => {
            (deps.error)(&error.to_string());
            Ok(1)
        }
        Ok(Ok(())) => Ok(i32::from(failed.load(std::sync::atomic::Ordering::Acquire))),
    }
}

pub async fn logout(args: &[String], deps: &McpCliDeps) -> Result<i32, McpCliUsageError> {
    let parsed = parse_mcp_cli_args(args, &[("local", McpCliOptionKind::Flag)])?;
    let name = match parsed.positionals.as_slice() {
        [name] => name.clone(),
        _ => {
            return Err(McpCliUsageError(
                "Usage: mhc mcp logout <server> [-l]".into(),
            ));
        }
    };
    let config = resolve(&name, &parsed, deps)?;
    let url = config.url.as_deref().unwrap_or("");
    let provider = McpOAuthProvider::new(McpTokenStore::new(&deps.agent_dir, &name, url));
    let mut pending = BTreeMap::new();
    run_logout(&name, &provider, &mut pending).map_err(|error| {
        McpCliUsageError(format!(
            "Could not sign out of MCP server \"{name}\": {error}"
        ))
    })?;
    (deps.log)(&format!("MCP server {name} logged out"));
    Ok(0)
}
