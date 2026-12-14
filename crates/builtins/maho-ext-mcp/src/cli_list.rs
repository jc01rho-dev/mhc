//! `mhc mcp list [--json]`: the same rows an interactive `/mcp status` prints (senpi `mcp/cli-list.ts`).
//!
//! It loads the same two config files the engine loads, attaches a headless service, and reports each
//! server's resolved state without starting one a config disables. An invalid entry or an enabled server
//! that does not connect makes the command exit 1.
use crate::{
    config::load_mcp_config,
    config_schema::{LoadMcpConfigOptions, McpServerState, ResolvedMcpServer},
    host_registry::HostMcpRegistry,
    service::McpService,
};
use std::sync::Arc;

/// One row of `list` (upstream `McpCliListRow`).
#[derive(Debug, Clone, PartialEq)]
pub struct McpCliListRow {
    pub name: String,
    pub source: String,
    pub enabled: bool,
    pub state: String,
    pub transport: Option<String>,
    pub tools: Option<usize>,
    pub error: Option<String>,
}

/// A whole `list` run: its rows, the load diagnostics, and whether either makes it a failure.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct McpCliListReport {
    pub rows: Vec<McpCliListRow>,
    pub diagnostics: Vec<String>,
}

impl McpCliListReport {
    /// Exit 1 when an entry is invalid or an enabled server did not connect, as upstream.
    pub fn failed(&self) -> bool {
        self.rows
            .iter()
            .any(|row| row.state == "invalid" || (row.enabled && row.state != "connected"))
    }

    pub fn to_json(&self) -> String {
        serde_json::json!({
            "servers": self.rows.iter().map(|row| serde_json::json!({
                "name": row.name,
                "source": row.source,
                "enabled": row.enabled,
                "state": row.state,
                "transport": row.transport,
                "tools": row.tools,
                "error": row.error,
            })).collect::<Vec<_>>(),
            "errors": self.diagnostics,
        })
        .to_string()
    }

    /// `name state source=... tools=N`, then one indented `error:` line, as upstream prints it.
    pub fn lines(&self) -> Vec<String> {
        if self.rows.is_empty() {
            return vec!["No MCP servers configured.".into()];
        }
        let mut lines = Vec::new();
        for row in &self.rows {
            let tools = row
                .tools
                .map_or_else(String::new, |tools| format!(" tools={tools}"));
            let note = if row.state == "untrusted" {
                " (project not trusted; ignored)"
            } else {
                ""
            };
            lines.push(format!(
                "{} {} source={}{tools}{note}",
                row.name, row.state, row.source
            ));
            if let Some(error) = &row.error {
                lines.push(format!("  error: {error}"));
            }
        }
        lines
    }
}

fn source_name(state: McpServerState) -> &'static str {
    match state {
        McpServerState::Enabled => "enabled",
        McpServerState::Disabled => "disabled",
        McpServerState::Untrusted => "untrusted",
        McpServerState::Invalid => "invalid",
    }
}

fn transport_name(transport: Option<crate::config_schema::Transport>) -> Option<String> {
    transport.map(|transport| {
        match transport {
            crate::config_schema::Transport::Stdio => "stdio",
            crate::config_schema::Transport::Http => "http",
        }
        .to_owned()
    })
}

/// `mhc mcp list [--json]`: connects every enabled server, and exits 1 when an entry is invalid or a
/// server did not connect (upstream `runMcpCliList`).
pub async fn run_cli_list(
    args: &[String],
    deps: &crate::cli::McpCliDeps,
) -> Result<i32, crate::cli_args::McpCliUsageError> {
    let parsed = crate::cli_args::parse_mcp_cli_args(
        args,
        &[("json", crate::cli_args::McpCliOptionKind::Flag)],
    )?;
    if !parsed.positionals.is_empty() {
        return Err(crate::cli_args::McpCliUsageError(
            "Usage: mhc mcp list [--json]".into(),
        ));
    }
    let json = parsed.flags.contains("json");
    let report = list_servers(deps).await;
    if json {
        (deps.log)(&report.to_json());
        for diagnostic in &report.diagnostics {
            (deps.error)(diagnostic);
        }
        // A load failure has no rows at all, so its diagnostics alone decide the code.
        return Ok(
            if report.failed() || (report.rows.is_empty() && !report.diagnostics.is_empty()) {
                1
            } else {
                0
            },
        );
    }
    for line in report.lines() {
        (deps.log)(&line);
    }
    for diagnostic in &report.diagnostics {
        (deps.error)(diagnostic);
    }
    Ok(i32::from(report.failed()))
}

/// Lists every configured server. A load failure is the report's one diagnostic and no rows.
pub async fn list_servers(deps: &crate::cli::McpCliDeps) -> McpCliListReport {
    let env = deps.env.clone();
    let config = match load_mcp_config(LoadMcpConfigOptions {
        cwd: &deps.cwd,
        agent_dir: &deps.agent_dir,
        env: &env,
        project_trusted: deps.project_trusted,
        home_dir: None,
        claude_config_dir: None,
    }) {
        Ok(config) => config,
        Err(error) => {
            return McpCliListReport {
                rows: Vec::new(),
                diagnostics: vec![error.to_string()],
            };
        }
    };
    let diagnostics = config.diagnostics.clone();
    let mut service = McpService::new(Arc::new(HostMcpRegistry::default()), 1);
    // The headless attach is what resolves each entry the way a session would; a failure there is a
    // diagnostic, never a silent empty list.
    let mut rows = Vec::new();
    let mut attach_error = None;
    if let Err(error) = service
        .attach_session(&deps.cwd, &deps.agent_dir, &env, deps.project_trusted, &[])
        .await
    {
        attach_error = Some(error.to_string());
    }
    for server in config.servers.values() {
        rows.push(row_for(server, &service).await);
    }
    let _ = service.dispose().await;
    let mut diagnostics = diagnostics;
    diagnostics.extend(attach_error);
    McpCliListReport { rows, diagnostics }
}

async fn row_for(server: &ResolvedMcpServer, service: &McpService) -> McpCliListRow {
    let base = McpCliListRow {
        name: server.name.clone(),
        source: serde_json::to_value(server.source)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default(),
        enabled: server.state == McpServerState::Enabled,
        state: state_name(server.state).to_owned(),
        transport: transport_name(server.transport),
        tools: None,
        error: server.problem.clone(),
    };
    if server.state != McpServerState::Enabled {
        return base;
    }
    // An enabled server is connected exactly as an interactive `/mcp test` connects it; the connection
    // belongs to `service` and ends with the command.
    match service.test_server(&server.name).await {
        Ok((_, tools)) => McpCliListRow {
            state: "connected".into(),
            tools: Some(tools),
            ..base
        },
        Err(failure) => {
            let state = connection_state_name(service, &server.name).await;
            McpCliListRow {
                state: state.to_owned(),
                error: Some(failure.error.to_string()),
                ..base
            }
        }
    }
}

fn state_name(state: McpServerState) -> &'static str {
    match state {
        McpServerState::Enabled => "enabled",
        McpServerState::Disabled => "disabled",
        McpServerState::Untrusted => "untrusted",
        McpServerState::Invalid => "invalid",
    }
}

/// The connection's live state, or `not_spawned` for a server `attach_session` never started.
async fn connection_state_name(service: &McpService, name: &str) -> &'static str {
    match service.connections.get(name) {
        Some(connection) => connection_state(connection.entry.lock().await.connection.state()),
        None => "not_spawned",
    }
}

fn connection_state(state: maho_ext_api::mcp_wire::ServerConnectionState) -> &'static str {
    use maho_ext_api::mcp_wire::ServerConnectionState;
    match state {
        ServerConnectionState::Disabled => "disabled",
        ServerConnectionState::Idle => "idle",
        ServerConnectionState::Connecting => "connecting",
        ServerConnectionState::Connected => "connected",
        ServerConnectionState::Degraded => "degraded",
        ServerConnectionState::Suspended => "suspended",
        ServerConnectionState::NeedsAuth => "needs_auth",
        ServerConnectionState::NeedsClientRegistration => "needs_client_registration",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Upstream `runMcpCliList`: the JSON shape is `{ servers, errors }`, and the plain shape is one
    // `name state source=...` line per row plus an indented `error:` line.
    #[test]
    fn the_json_and_plain_shapes_match_upstream() {
        let report = McpCliListReport {
            rows: vec![
                McpCliListRow {
                    name: "fx".into(),
                    source: "global".into(),
                    enabled: true,
                    state: "disabled".into(),
                    transport: Some("stdio".into()),
                    tools: None,
                    error: None,
                },
                McpCliListRow {
                    name: "broken".into(),
                    source: "project".into(),
                    enabled: false,
                    state: "invalid".into(),
                    transport: None,
                    tools: None,
                    error: Some("needs a url".into()),
                },
            ],
            diagnostics: vec!["a diagnostic".into()],
        };
        assert_eq!(
            report.lines(),
            vec![
                "fx disabled source=global".to_owned(),
                "broken invalid source=project".to_owned(),
                "  error: needs a url".to_owned(),
            ]
        );
        let json: serde_json::Value = serde_json::from_str(&report.to_json()).unwrap();
        assert_eq!(json["servers"][0]["name"], serde_json::json!("fx"));
        assert_eq!(json["servers"][0]["state"], serde_json::json!("disabled"));
        assert_eq!(
            json["servers"][1]["error"],
            serde_json::json!("needs a url")
        );
        assert_eq!(json["errors"], serde_json::json!(["a diagnostic"]));
        assert!(report.failed(), "an invalid entry fails the command");
    }

    #[test]
    fn an_empty_or_healthy_report_is_not_a_failure() {
        assert_eq!(
            McpCliListReport::default().lines(),
            vec!["No MCP servers configured.".to_owned()]
        );
        assert!(!McpCliListReport::default().failed());
        let connected = McpCliListReport {
            rows: vec![McpCliListRow {
                name: "fx".into(),
                source: "global".into(),
                enabled: true,
                state: "connected".into(),
                transport: Some("stdio".into()),
                tools: Some(2),
                error: None,
            }],
            diagnostics: Vec::new(),
        };
        assert!(!connected.failed());
        assert_eq!(
            connected.lines(),
            vec!["fx connected source=global tools=2".to_owned()]
        );
    }
}
