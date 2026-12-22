//! Storage layout constants and path builders for memory identities.
//!
//! Layout: `<memory-root>/agents/<safe-id>/{repo,runtime/...}` where
//! `memory-root` is the `OMO_MEMORY_HOME` override or `~/.omo/memory`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::support::paths::resolve_from;

pub const MEMORY_ROOT_ENV_VAR: &str = "MAHO_MEMORY_HOME";
pub const AGENTS_DIRNAME: &str = "agents";
pub const REPO_DIRNAME: &str = "repo";
pub const RUNTIME_DIRNAME: &str = "runtime";

pub const RUNTIME_SUBDIRNAMES: [&str; 15] = [
    "locks",
    "transcripts",
    "reflection",
    "reflection-sessions",
    "worktrees",
    "viewers",
    "push-queue",
    "facts-queue",
    "facts",
    "notices",
    "tool-receipts",
    "recall",
    "memory-usage",
    "memory-maintenance",
    "child-work",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryIdentityPaths {
    pub root: PathBuf,
    pub repo: PathBuf,
    pub runtime: PathBuf,
    pub locks: PathBuf,
    pub transcripts: PathBuf,
    pub reflection: PathBuf,
    pub reflection_sessions: PathBuf,
    pub worktrees: PathBuf,
    pub viewers: PathBuf,
    pub push_queue: PathBuf,
    pub facts_queue: PathBuf,
    pub facts: PathBuf,
    pub notices: PathBuf,
    pub tool_receipts: PathBuf,
    /// Recall runtime tree: per-session surfaced-path ledgers and pending gate nudges.
    pub recall: PathBuf,
    pub recall_ledger: PathBuf,
    pub recall_pending: PathBuf,
    pub memory_usage: PathBuf,
    pub memory_maintenance: PathBuf,
    /// The one stable working directory every background memory child runs in (senpi#8850). A
    /// per-run cwd made each run a never-seen folder to harnesses that key sessions and folder
    /// trust by directory.
    pub child_work: PathBuf,
}

/// `<OMO_HOME>/memory` when `OMO_HOME` is set, else `~/.omo/memory` (Windows: `%USERPROFILE%\.omo\memory`).
pub fn default_memory_root() -> PathBuf {
    omo_home_from_env(&home_directory(), std::env::var("OMO_HOME").ok().as_deref()).join("memory")
}

/// `OMO_MEMORY_HOME` when set and non-blank (resolved against `cwd`), else `<OMO_HOME>/memory`
/// when `OMO_HOME` is set in `env`, else the default root.
pub fn resolve_memory_root(env: &BTreeMap<String, String>, cwd: &Path) -> PathBuf {
    if let Some(override_path) = env
        .get(MEMORY_ROOT_ENV_VAR)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        return resolve_from(cwd, Path::new(override_path));
    }
    if let Some(omo_home) = env
        .get("OMO_HOME")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        return resolve_from(cwd, Path::new(omo_home)).join("memory");
    }
    default_memory_root()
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

pub fn build_identity_paths(memory_root: &Path, id: &str) -> MemoryIdentityPaths {
    let root = memory_root.join(AGENTS_DIRNAME).join(id);
    let runtime = root.join(RUNTIME_DIRNAME);
    MemoryIdentityPaths {
        repo: root.join(REPO_DIRNAME),
        locks: runtime.join("locks"),
        transcripts: runtime.join("transcripts"),
        reflection: runtime.join("reflection"),
        reflection_sessions: runtime.join("reflection-sessions"),
        worktrees: runtime.join("worktrees"),
        viewers: runtime.join("viewers"),
        push_queue: runtime.join("push-queue"),
        facts_queue: runtime.join("facts-queue"),
        facts: runtime.join("facts"),
        notices: runtime.join("notices"),
        tool_receipts: runtime.join("tool-receipts"),
        recall: runtime.join("recall"),
        recall_ledger: runtime.join("recall").join("ledger"),
        recall_pending: runtime.join("recall").join("pending"),
        memory_usage: runtime.join("memory-usage"),
        memory_maintenance: runtime.join("memory-maintenance"),
        child_work: runtime.join("child-work"),
        runtime,
        root,
    }
}

/// The process home directory, matching `os.homedir()` as closely as the
/// standard library allows.
pub fn home_directory() -> PathBuf {
    for key in ["HOME", "USERPROFILE"] {
        if let Ok(value) = std::env::var(key)
            && !value.trim().is_empty()
        {
            return PathBuf::from(value);
        }
    }
    if let (Ok(drive), Ok(path)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH"))
        && !path.trim().is_empty()
    {
        return PathBuf::from(format!("{drive}{path}"));
    }
    PathBuf::from(".")
}

#[cfg(test)]
#[path = "layout_tests.rs"]
mod tests;
