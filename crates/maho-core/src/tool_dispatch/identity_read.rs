//! Pre-dispatch identity path check for `read` and `grep` tool calls
//! (senpi `core/tool-dispatch/identity-read.ts`, senpi#7528).

use std::path::{Path, PathBuf};

use maho_machine_ops::check_identity_access;
use serde_json::Value;

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
}

fn expand_home_prefix(raw: &str) -> String {
    for prefix in ["~", "$HOME", "${HOME}"] {
        if let Some(rest) = raw.strip_prefix(prefix)
            && rest.starts_with('/')
            && let Some(home) = home_dir()
        {
            return format!("{}{rest}", home.to_string_lossy());
        }
    }
    raw.to_owned()
}

pub async fn check_tool_identity_path(
    name: &str,
    params: &Value,
    root: &Path,
) -> Result<(), String> {
    if name != "read" && name != "grep" {
        return Ok(());
    }
    let Some(raw) = params.get("path").and_then(Value::as_str) else {
        return Ok(());
    };
    let expanded = expand_home_prefix(raw);
    let target = if name == "read" {
        maho_tools::path_utils::resolve_read_path_async(&expanded, root)
            .await
            .map_err(|error| error.to_string())?
    } else {
        maho_machine_ops::node_path::resolve(root, Path::new(&expanded))
    };
    check_identity_access(&target)
        .await
        .map_err(|error| error.message)
}
