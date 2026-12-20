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
    let agent_dir = PathBuf::from(maho_core::config::resolve_agent_dir_with(
        &cwd_label,
        home_dir,
        env_override.as_deref(),
        env,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[tokio::test]
    async fn a_relocated_brand_home_writes_the_global_mcp_config_into_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("user");
        let brand = tmp.path().join("app-home");
        let env = HashMap::from([(
            maho_core::config::env_home_var(),
            brand.to_string_lossy().into_owned(),
        )]);
        let code = run_mcp_command(
            &argv(&["mcp", "add", "docs", "--url", "https://example.test/mcp"]),
            &env,
            &home.to_string_lossy(),
        )
        .await
        .expect("answered");
        assert_eq!(code, 0);
        let written = brand.join("agent").join("mcp.json");
        assert!(written.is_file(), "expected {}", written.display());
        assert!(!home.join(maho_core::config::config_dir_name()).exists());
    }

    #[tokio::test]
    async fn an_unrelocated_brand_home_writes_the_global_mcp_config_under_home() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("user");
        let code = run_mcp_command(
            &argv(&["mcp", "add", "docs", "--url", "https://example.test/mcp"]),
            &HashMap::new(),
            &home.to_string_lossy(),
        )
        .await
        .expect("answered");
        assert_eq!(code, 0);
        let written = home
            .join(maho_core::config::config_dir_name())
            .join("agent/mcp.json");
        assert!(written.is_file(), "expected {}", written.display());
    }

    #[tokio::test]
    async fn other_commands_are_not_answered() {
        assert!(
            run_mcp_command(&argv(&["config"]), &HashMap::new(), "/h")
                .await
                .is_none()
        );
    }
}
