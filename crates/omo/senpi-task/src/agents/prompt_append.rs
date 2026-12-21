//! `agents.<name>.prompt_append` `file://` resolution (`agents/prompt-append.ts`, omo #9560).
//!
//! The config view keeps the `file://` reference; only the agent table holds the file's content.
//! Each value resolves in the roots of the config layer that carries it: a project value only
//! inside the project, a user value also in `~/.omo` and `~/.senpi`, and no value in the engine's
//! own agent directories (credentials, model config, session transcripts).

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use omo_config_core::{
    LoadOmoConfigOptions, OmoConfigEnv, OmoConfigRawLayer, SCOPE_USER, load_omo_config,
    process_env, resolve_home_dir, resolve_user_omo_config_path,
};
use serde_json::Value;

use super::prompt_append_read::{
    PromptAppendFailureReason, PromptAppendResolution, read_authorized_file,
};

const AGENT_DIR_ENV_NAMES: [&str; 4] = [
    "MAHO_CODING_AGENT_DIR",
    "OMO_CODING_AGENT_DIR",
    "SENPI_CODING_AGENT_DIR",
    "PI_CODING_AGENT_DIR",
];
const AGENT_HOME_SENTINEL: &str = "settings.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptAppendScope {
    Project,
    User,
}

#[derive(Debug, Clone)]
pub struct PromptAppendRoots<'a> {
    pub project_dir: &'a Path,
    pub home_dir: &'a Path,
    pub env: &'a OmoConfigEnv,
    pub scope: PromptAppendScope,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptAppendDiagnostic {
    pub agent: String,
    /// The omo config file that carries the offending value.
    pub path: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedAgentPromptAppends {
    pub appends: BTreeMap<String, String>,
    pub diagnostics: Vec<PromptAppendDiagnostic>,
}

/// Resolves one value: literal text comes back unchanged; a `file://` URI is read from disk
/// (`~/` expanded against the home directory, relative paths against the project directory).
pub fn resolve_prompt_append(value: &str, roots: &PromptAppendRoots<'_>) -> PromptAppendResolution {
    let Some(encoded) = value.strip_prefix("file://") else {
        return PromptAppendResolution::Resolved(value.to_string());
    };
    let Some(decoded) = percent_decode(encoded) else {
        return PromptAppendResolution::failed(PromptAppendFailureReason::MalformedUri, None);
    };
    let home_relative = decoded
        .strip_prefix("~/")
        .or_else(|| cfg!(windows).then(|| decoded.strip_prefix("~\\")).flatten());
    let expanded = match home_relative {
        Some(rest) => roots.home_dir.join(rest),
        None => PathBuf::from(&decoded),
    };
    let file_path = normalize(&roots.project_dir.join(expanded));
    if !is_allowed(&file_path, roots, &|root| Some(normalize(root))) {
        return PromptAppendResolution::failed(
            PromptAppendFailureReason::PathRejected,
            Some(file_path),
        );
    }
    let Ok(canonical_path) = std::fs::canonicalize(&file_path) else {
        return PromptAppendResolution::failed(
            PromptAppendFailureReason::MissingFile,
            Some(file_path),
        );
    };
    // The read follows symlinks, so a project-local link to an outside file passes the lexical
    // check above; the canonical path must be inside an allowed root as well.
    if !is_allowed(&canonical_path, roots, &canonical_root) {
        return PromptAppendResolution::failed(
            PromptAppendFailureReason::PathRejected,
            Some(file_path),
        );
    }
    read_authorized_file(&file_path, &canonical_path, &|opened| {
        is_allowed(opened, roots, &canonical_root)
    })
}

/// Resolves every `agents.<name>.prompt_append` `file://` reference of `config`, each against the
/// roots of the layer that carries it. Literal values are not listed: they reach the agent table
/// through the config itself.
pub fn resolve_agent_prompt_appends(
    config: &Value,
    project_dir: &Path,
    layers: &[OmoConfigRawLayer],
    env: &OmoConfigEnv,
) -> ResolvedAgentPromptAppends {
    let home_dir = PathBuf::from(resolve_home_dir(env));
    let mut resolved = ResolvedAgentPromptAppends::default();
    let Some(agents) = config.get("agents").and_then(Value::as_object) else {
        return resolved;
    };
    for (agent, definition) in agents {
        let Some(value) = definition.get("prompt_append").and_then(Value::as_str) else {
            continue;
        };
        if !value.starts_with("file://") {
            continue;
        }
        let roots = PromptAppendRoots {
            project_dir,
            home_dir: &home_dir,
            env,
            scope: prompt_append_scope(layers, agent, value),
        };
        match resolve_prompt_append(value, &roots) {
            PromptAppendResolution::Resolved(content) => {
                resolved.appends.insert(agent.clone(), content);
            }
            PromptAppendResolution::Failed {
                reason,
                target_path,
            } => resolved.diagnostics.push(PromptAppendDiagnostic {
                agent: agent.clone(),
                path: prompt_append_config_path(layers, agent, value, env),
                message: prompt_append_failure_message(
                    agent,
                    value,
                    reason,
                    target_path.as_deref(),
                ),
            }),
        }
    }
    resolved
}

/// [`resolve_agent_prompt_appends`] over the Senpi config layers of `project_dir` (the task
/// engine's composition, which holds the merged config but not the layers it came from).
pub fn load_agent_prompt_appends(
    config: &Value,
    project_dir: &Path,
    env: Option<OmoConfigEnv>,
) -> ResolvedAgentPromptAppends {
    let env = env.unwrap_or_else(process_env);
    let loaded = load_omo_config(&LoadOmoConfigOptions {
        cwd: Some(project_dir.to_string_lossy().into_owned()),
        env: Some(env.clone()),
        file_system: None,
        harness: Some("senpi".to_string()),
        platform: None,
        profile: None,
    });
    resolve_agent_prompt_appends(config, project_dir, &loaded.layers, &env)
}

pub fn prompt_append_failure_message(
    agent: &str,
    value: &str,
    reason: PromptAppendFailureReason,
    target_path: Option<&Path>,
) -> String {
    let at = target_path.map_or_else(String::new, |path| format!(": {}", path.display()));
    let reason = match reason {
        PromptAppendFailureReason::MalformedUri => {
            "malformed file URI (invalid percent-encoding)".to_string()
        }
        PromptAppendFailureReason::PathRejected => format!(
            "resolved outside the allowed roots (the project directory; ~/.omo and ~/.senpi only for a value from the user config, never engine state){at}"
        ),
        PromptAppendFailureReason::TooLarge => format!(
            "file is larger than {} bytes{at}",
            super::prompt_append_read::PROMPT_APPEND_MAX_BYTES
        ),
        PromptAppendFailureReason::MissingFile => format!("file does not exist{at}"),
        PromptAppendFailureReason::UnreadableFile => format!("file could not be read{at}"),
    };
    format!("agents.{agent}.prompt_append could not be resolved ({reason}): {value}")
}

/// A value is a user value only when every layer that carries it is the user config: a project
/// layer that sets the same text (top level, harness block or profile) makes it a project value,
/// and a value no layer carries resolves as a project one.
pub fn prompt_append_scope(
    layers: &[OmoConfigRawLayer],
    agent: &str,
    value: &str,
) -> PromptAppendScope {
    let mut carriers = layers
        .iter()
        .filter(|layer| record_carries(&layer.config, agent, value))
        .peekable();
    if carriers.peek().is_some() && carriers.all(|layer| layer.source.scope == SCOPE_USER) {
        PromptAppendScope::User
    } else {
        PromptAppendScope::Project
    }
}

fn prompt_append_config_path(
    layers: &[OmoConfigRawLayer],
    agent: &str,
    value: &str,
    env: &OmoConfigEnv,
) -> String {
    layers
        .iter()
        .find(|layer| record_carries(&layer.config, agent, value))
        .or_else(|| layers.iter().find(|layer| layer.source.loaded))
        .map_or_else(
            || resolve_user_omo_config_path(env),
            |layer| layer.source.path.clone(),
        )
}

fn record_carries(record: &Value, agent: &str, value: &str) -> bool {
    let Some(entries) = record.as_object() else {
        return false;
    };
    let direct = entries
        .get("agents")
        .and_then(|agents| agents.get(agent))
        .and_then(|definition| definition.get("prompt_append"))
        .and_then(Value::as_str)
        == Some(value);
    direct
        || entries
            .values()
            .any(|nested| record_carries(nested, agent, value))
}

fn is_allowed(
    target: &Path,
    roots: &PromptAppendRoots<'_>,
    map_root: &dyn Fn(&Path) -> Option<PathBuf>,
) -> bool {
    let inside = |root: &Path| map_root(root).is_some_and(|mapped| target.starts_with(mapped));
    let in_project = inside(roots.project_dir);
    let omo_home = omo_home_from_env(
        roots.home_dir,
        roots.env.get("OMO_HOME").map(String::as_str),
    );
    let in_home = roots.scope == PromptAppendScope::User
        && (inside(&omo_home) || inside(&roots.home_dir.join(".senpi")));
    (in_project || in_home) && !is_engine_state(target, roots, map_root, &inside)
}

/// Every directory an agent-directory override names, both nested defaults, and the legacy flat
/// layout (a pre-unification release wrote its state straight into `~/.omo`: every top-level
/// file there and its sessions).
fn is_engine_state(
    target: &Path,
    roots: &PromptAppendRoots<'_>,
    map_root: &dyn Fn(&Path) -> Option<PathBuf>,
    inside: &dyn Fn(&Path) -> bool,
) -> bool {
    let configured = AGENT_DIR_ENV_NAMES.iter().filter_map(|name| {
        let value = roots.env.get(*name)?.trim();
        if value.is_empty() {
            return None;
        }
        std::path::absolute(value).ok().map(|path| normalize(&path))
    });
    let omo_home = omo_home_from_env(
        roots.home_dir,
        roots.env.get("OMO_HOME").map(String::as_str),
    );
    let defaults = [
        omo_home.join("agent"),
        roots.home_dir.join(".senpi").join("agent"),
    ];
    if configured.chain(defaults).any(|store| inside(&store)) {
        return true;
    }
    let flat = omo_home;
    if !flat.join(AGENT_HOME_SENTINEL).exists() {
        return false;
    }
    if inside(&flat.join("sessions")) {
        return true;
    }
    map_root(&flat).is_some_and(|mapped| {
        target
            .strip_prefix(mapped)
            .is_ok_and(|nested| nested.components().count() == 1)
    })
}

fn canonical_root(root: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(root).ok()
}

/// Lexical `.`/`..` resolution (`path.resolve` without touching the disk).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `decodeURIComponent`: `None` for an invalid escape or a result that is not UTF-8.
fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = bytes.get(index + 1..index + 3)?;
            if !hex.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            out.push(u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn omo_home_from_env(home: &std::path::Path, configured: Option<&str>) -> std::path::PathBuf {
    let Some(raw) = configured.map(str::trim).filter(|value| !value.is_empty()) else {
        return home.join(".omo");
    };
    let absolute = std::path::absolute(std::path::Path::new(raw))
        .unwrap_or_else(|_| std::path::PathBuf::from(raw));
    let mut normalized = std::path::PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}
