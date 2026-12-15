//! `mhc mcp ...`: the shell entry point for MCP server management (senpi `mcp/cli.ts`
//! `runMcpCliProcess`).
//!
//! A metadata command: it answers before settings, extensions or any host is loaded, because it only edits
//! the two config files and — for `list`/`login` — drives the builtin MCP service directly.
use std::path::PathBuf;

/// Runs `mhc mcp ...` for the real process: stdout/stderr, the process environment, the saved project trust
/// decision (never a prompt), and the platform browser. Returns the exit code, or `None` for any other argv.
pub async fn run_mcp_command(
    args: &[String],
    env: &std::collections::HashMap<String, String>,
    home_dir: &str,
) -> Option<i32> {
    if args.first().map(String::as_str) != Some("mcp") {
        return None;
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let cwd_label = cwd.to_string_lossy().into_owned();
    let env_override = maho_core::brand::env_value("CODING_AGENT_DIR", env);
    let agent_dir = PathBuf::from(maho_core::config::resolve_agent_dir(
        &cwd_label,
        home_dir,
        env_override.as_deref(),
    ));
    // A saved decision only: an unreadable or absent store means not trusted, never a prompt (upstream reads
    // `new ProjectTrustStore(agentDir).get(cwd) === true`).
    let project_trusted =
        maho_core::trust_manager::ProjectTrustStore::new(&agent_dir.to_string_lossy())
            .get(&cwd_label)
            .ok()
            .flatten()
            .unwrap_or(false);
    let log = |line: &str| println!("{line}");
    let error = |line: &str| eprintln!("{line}");
    let deps = maho_ext_mcp::cli::McpCliDeps {
        cwd,
        project_trusted,
        agent_dir,
        env: env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        log: std::sync::Arc::new(log),
        error: std::sync::Arc::new(error),
    };
    Some(maho_ext_mcp::cli::run_mcp_cli(&args[1..], &deps).await)
}
