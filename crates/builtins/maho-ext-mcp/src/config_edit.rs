use crate::{
    config::{McpConfigValidationError, validate_raw},
    config_schema::{McpServerConfig, RawConfig, Transport},
};
use std::{
    fs,
    path::{Path, PathBuf},
};
pub fn get_global_mcp_config_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("mcp.json")
}
fn read_global(path: &Path) -> Result<RawConfig, McpConfigValidationError> {
    if !path.exists() {
        return Ok(RawConfig::default());
    }
    let data = fs::read_to_string(path).map_err(|e| McpConfigValidationError(e.to_string()))?;
    validate_raw(serde_json::from_str(&data).map_err(|e| McpConfigValidationError(e.to_string()))?)
}
fn write_validated(path: &Path, config: &RawConfig) -> Result<(), McpConfigValidationError> {
    validate_raw(
        serde_json::to_value(config).map_err(|e| McpConfigValidationError(e.to_string()))?,
    )?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| McpConfigValidationError(e.to_string()))?;
    }
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .map_err(|e| McpConfigValidationError(e.to_string()))?;
    use std::io::Write;
    writeln!(
        file,
        "{}",
        serde_json::to_string_pretty(config)
            .map_err(|e| McpConfigValidationError(e.to_string()))?
    )
    .map_err(|e| McpConfigValidationError(e.to_string()))
}
pub fn add_global_mcp_server(
    agent_dir: &Path,
    name: &str,
    server: &McpServerConfig,
) -> Result<PathBuf, McpConfigValidationError> {
    let path = get_global_mcp_config_path(agent_dir);
    let mut config = read_global(&path)?;
    let stripped = match server.transport {
        Some(Transport::Http) => McpServerConfig {
            transport: Some(Transport::Http),
            url: Some(server.url.clone().unwrap_or_default()),
            ..Default::default()
        },
        _ => McpServerConfig {
            transport: Some(Transport::Stdio),
            command: Some(server.command.clone().unwrap_or_default()),
            args: server.args.clone(),
            ..Default::default()
        },
    };
    config
        .mcp_servers
        .get_or_insert_with(Default::default)
        .insert(name.into(), stripped);
    write_validated(&path, &config)?;
    Ok(path)
}
/// The config file as raw JSON (upstream `EditableMcpConfig`).
///
/// An edit touches one entry, checked by its own caller, so a sibling entry that is invalid must not block
/// it; only the envelope is required to be JSON. The interactive writers above validate the whole file,
/// which is right for a command that rewrites resolved state, and wrong for `mhc mcp add|remove`.
fn read_editable_config(path: &Path) -> Result<serde_json::Value, McpConfigValidationError> {
    if !path.exists() {
        return Ok(serde_json::json!({}));
    }
    let data = fs::read_to_string(path).map_err(|e| McpConfigValidationError(e.to_string()))?;
    let value: serde_json::Value =
        serde_json::from_str(&data).map_err(|e| McpConfigValidationError(e.to_string()))?;
    if !value.is_object() {
        return Err(McpConfigValidationError(format!(
            "{} is not a JSON object.",
            path.display()
        )));
    }
    Ok(value)
}

/// Writes a raw config document, creating parents and keeping the file `0600`.
fn write_editable_config(
    path: &Path,
    config: &serde_json::Value,
) -> Result<(), McpConfigValidationError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| McpConfigValidationError(e.to_string()))?;
    }
    let payload = format!(
        "{}\n",
        serde_json::to_string_pretty(config)
            .map_err(|e| McpConfigValidationError(e.to_string()))?
    );
    // Write to a temp file in the same directory, then rename, so a crash or write error can never leave
    // `mcp.json` truncated or empty. The mode is applied to the temp file before the rename, so it holds
    // for pre-existing files too (not only newly created ones).
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("mcp.json")
    ));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true).mode(0o600);
        let mut file = opts
            .open(&tmp)
            .map_err(|e| McpConfigValidationError(e.to_string()))?;
        use std::io::Write;
        file.write_all(payload.as_bytes())
            .map_err(|e| McpConfigValidationError(e.to_string()))?;
        file.sync_all()
            .map_err(|e| McpConfigValidationError(e.to_string()))?;
    }
    #[cfg(not(unix))]
    {
        fs::write(&tmp, payload.as_bytes()).map_err(|e| McpConfigValidationError(e.to_string()))?;
    }
    fs::rename(&tmp, path).map_err(|e| McpConfigValidationError(e.to_string()))?;
    Ok(())
}

/// Adds one declaration to `path` (upstream `addMcpServerEntry`).
///
/// The entry is checked by the single-server validator before anything is written, an existing name is
/// refused so `add` never silently replaces a server, and every other entry and unknown key is kept
/// exactly as it was — a shell edit must not reformat someone else's file into a lossy shape.
pub fn add_mcp_server_entry(
    path: &Path,
    name: &str,
    entry: serde_json::Value,
) -> Result<(), McpConfigValidationError> {
    if let Some(problem) = crate::config::validate_mcp_server_declaration(name, entry.clone()) {
        return Err(McpConfigValidationError(problem));
    }
    let mut config = read_editable_config(path)?;
    let servers = config
        .as_object_mut()
        .map(|object| {
            object
                .entry("mcpServers")
                .or_insert_with(|| serde_json::json!({}))
        })
        .expect("read_editable_config returns an object");
    let servers = servers
        .as_object_mut()
        .ok_or_else(|| McpConfigValidationError("mcpServers must be an object.".into()))?;
    if servers.contains_key(name) {
        return Err(McpConfigValidationError(format!(
            "MCP server \"{name}\" already exists in {}.",
            path.display()
        )));
    }
    servers.insert(name.into(), entry);
    write_editable_config(path, &config)
}

/// Removes one declaration; `Ok(false)` when the file or the server is not there, so a caller can say where
/// the server actually lives instead of failing silently.
pub fn remove_mcp_server_entry(path: &Path, name: &str) -> Result<bool, McpConfigValidationError> {
    // A missing file is "not there"; a file we cannot read or parse is a real failure and must not read as "not
    // found", or the caller reports "this server lives elsewhere" over a broken config.
    if !path.exists() {
        return Ok(false);
    }
    let mut config = read_editable_config(path)?;
    let removed = {
        let servers = match config
            .as_object_mut()
            .and_then(|object| object.get_mut("mcpServers"))
        {
            None => return Ok(false),
            Some(value) => value
                .as_object_mut()
                .ok_or_else(|| McpConfigValidationError("mcpServers must be an object.".into()))?,
        };
        servers.remove(name).is_some()
    };
    if !removed {
        return Ok(false);
    }
    write_editable_config(path, &config)?;
    Ok(true)
}

/// Whether `path` declares `name` (the hint a failed `remove` prints).
pub fn has_mcp_server_entry(path: &Path, name: &str) -> bool {
    read_editable_config(path)
        .ok()
        .and_then(|config| {
            config
                .get("mcpServers")
                .and_then(serde_json::Value::as_object)
                .map(|servers| servers.contains_key(name))
        })
        .unwrap_or(false)
}

pub fn set_global_mcp_server_enabled(
    agent_dir: &Path,
    name: &str,
    enabled: bool,
) -> Result<bool, McpConfigValidationError> {
    let path = get_global_mcp_config_path(agent_dir);
    let mut config = read_global(&path)?;
    let Some(server) = config.mcp_servers.as_mut().and_then(|m| m.get_mut(name)) else {
        return Ok(false);
    };
    server.enabled = Some(enabled);
    write_validated(&path, &config)?;
    Ok(true)
}
/// Upstream `updateMcpServerConfig`: patch `enabled`/`exposure` of one server in a resolved global or
/// project source, retaining placeholders, reference objects and unrelated fields. `Ok(false)` when the
/// server is no longer in that file.
pub fn update_mcp_server_config(
    path: &Path,
    name: &str,
    enabled: Option<bool>,
    exposure: Option<crate::config_schema::Exposure>,
) -> Result<bool, McpConfigValidationError> {
    let error = |e: &dyn std::fmt::Display| McpConfigValidationError(e.to_string());
    let mut raw = if path.exists() {
        let data = fs::read_to_string(path).map_err(|e| error(&e))?;
        serde_json::from_str::<serde_json::Value>(&data).map_err(|e| error(&e))?
    } else {
        serde_json::json!({})
    };
    validate_raw(raw.clone())?;
    let Some(server) = raw
        .get_mut("mcpServers")
        .and_then(|servers| servers.get_mut(name))
        .and_then(serde_json::Value::as_object_mut)
    else {
        return Ok(false);
    };
    if let Some(enabled) = enabled {
        server.insert("enabled".into(), serde_json::Value::Bool(enabled));
    }
    if let Some(exposure) = exposure {
        server.insert(
            "exposure".into(),
            serde_json::to_value(exposure).map_err(|e| error(&e))?,
        );
    }
    validate_raw(raw.clone())?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| error(&e))?;
    }
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path).map_err(|e| error(&e))?;
    use std::io::Write;
    writeln!(
        file,
        "{}",
        serde_json::to_string_pretty(&raw).map_err(|e| error(&e))?
    )
    .map_err(|e| error(&e))?;
    Ok(true)
}
