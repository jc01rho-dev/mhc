//! Port of senpi packages/coding-agent/src/core/trust-manager.ts.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use maho_support::{read_text, replace_file};
use serde_json::Value;

use crate::config::config_dir_name;
use crate::lockfile_policy::{FILE_STORAGE_SYNC_LOCK_BUDGET_MS, acquire_lock_sync};
use crate::paths::{PathInputOptions, canonicalize_path, canonicalize_path_strict, resolve_path};
use crate::text::strip_bom;

pub type ProjectTrustDecision = Option<bool>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTrustStoreEntry {
    pub path: String,
    pub decision: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTrustUpdate {
    pub path: String,
    pub decision: ProjectTrustDecision,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTrustOption {
    pub label: String,
    pub trusted: bool,
    pub updates: Vec<ProjectTrustUpdate>,
    pub saved_path: Option<String>,
}

/// Project files whose presence alone asks for a trust decision (senpi `TRUST_GATED_PROJECT_CONTENT.files`,
/// trust-gated-content.ts): the settings manager prefers the `.jsonc` spelling, and the loop and codemode
/// files load their own content while an untrusted project's are skipped. The hooks files are here because a
/// project `hooks.json` names shell commands and a project `hooks-state.json` marks them trusted (senpi
/// `c3d449bb4c`); `websearch.json` sends the project's key to the project's endpoint (`e4a8434643`).
pub const TRUST_GATED_PROJECT_FILES: [&str; 12] = [
    "settings.json",
    "settings.jsonc",
    "mcp.json",
    // A project LSP config maps file extensions to servers that may be looked up in the
    // checkout's `node_modules/.bin`, so it must not make a project trusted by default.
    "lsp-client.json",
    "hooks.json",
    "hooks-state.json",
    "websearch.json",
    "loop.md",
    "permissions-approved.jsonl",
    "codemode.json",
    "SYSTEM.md",
    "APPEND_SYSTEM.md",
];

/// Project directories whose presence alone asks for a trust decision (senpi
/// `TRUST_GATED_PROJECT_CONTENT.directories`).
pub const TRUST_GATED_PROJECT_DIRECTORIES: [&str; 4] =
    ["extensions", "skills", "prompts", "themes"];

/// Earlier product names whose config folder still gates (senpi `TRUST_GATED_PROJECT_CONTENT.configDirs`).
pub const TRUST_GATED_LEGACY_CONFIG_DIRS: [&str; 2] = [".pi", ".senpi"];

fn resolve(input: &str) -> String {
    resolve_path(input, input, &PathInputOptions::default())
}

/// A workspace path the filesystem will not confirm must not be keyed by its raw spelling.
pub fn normalize_cwd(cwd: &str) -> String {
    let resolved = resolve(cwd);
    canonicalize_path_strict(&resolved).unwrap_or(resolved)
}

fn parent_dir(path: &str) -> Option<String> {
    let parent = Path::new(path).parent()?.to_string_lossy().into_owned();
    if parent == path { None } else { Some(parent) }
}

pub fn find_nearest_trust_entry(
    data: &BTreeMap<String, Option<bool>>,
    cwd: &str,
) -> Option<ProjectTrustStoreEntry> {
    let mut current_dir = normalize_cwd(cwd);
    loop {
        if let Some(Some(decision)) = data.get(&current_dir) {
            return Some(ProjectTrustStoreEntry {
                path: current_dir,
                decision: *decision,
            });
        }
        match parent_dir(&current_dir) {
            Some(parent) => current_dir = parent,
            None => return None,
        }
    }
}

pub fn get_project_trust_parent_path(cwd: &str) -> Option<String> {
    let trust_path = normalize_cwd(cwd);
    parent_dir(&trust_path)
}

pub fn get_project_trust_options(cwd: &str, include_session_only: bool) -> Vec<ProjectTrustOption> {
    let trust_path = normalize_cwd(cwd);
    let mut options = vec![ProjectTrustOption {
        label: "Trust".to_owned(),
        trusted: true,
        updates: vec![ProjectTrustUpdate {
            path: trust_path.clone(),
            decision: Some(true),
        }],
        saved_path: Some(trust_path.clone()),
    }];
    if let Some(parent_path) = get_project_trust_parent_path(cwd) {
        options.push(ProjectTrustOption {
            label: format!("Trust parent folder ({parent_path})"),
            trusted: true,
            updates: vec![
                ProjectTrustUpdate {
                    path: parent_path.clone(),
                    decision: Some(true),
                },
                ProjectTrustUpdate {
                    path: trust_path.clone(),
                    decision: None,
                },
            ],
            saved_path: Some(parent_path),
        });
    }
    if include_session_only {
        options.push(ProjectTrustOption {
            label: "Trust (this session only)".to_owned(),
            trusted: true,
            updates: Vec::new(),
            saved_path: None,
        });
    }
    options.push(ProjectTrustOption {
        label: "Do not trust".to_owned(),
        trusted: false,
        updates: vec![ProjectTrustUpdate {
            path: trust_path.clone(),
            decision: Some(false),
        }],
        saved_path: Some(trust_path),
    });
    if include_session_only {
        options.push(ProjectTrustOption {
            label: "Do not trust (this session only)".to_owned(),
            trusted: false,
            updates: Vec::new(),
            saved_path: None,
        });
    }
    options
}

pub type TrustFile = BTreeMap<String, Option<bool>>;

pub fn read_trust_text(path: &str) -> Result<Option<String>, String> {
    match read_text(Path::new(path)) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("Failed to read trust store {path}: {error}")),
    }
}

pub fn parse_trust_file(path: &str, content: &str) -> Result<TrustFile, String> {
    let parsed: Value = serde_json::from_str(strip_bom(content))
        .map_err(|error| format!("Failed to read trust store {path}: {error}"))?;
    let Some(object) = parsed.as_object() else {
        return Err(format!("Invalid trust store {path}: expected an object"));
    };
    let mut data = TrustFile::new();
    for (key, value) in object {
        let decision = match value {
            Value::Bool(decision) => Some(*decision),
            Value::Null => None,
            _ => {
                return Err(format!(
                    "Invalid trust store {path}: value for {} must be true, false, or null",
                    serde_json::to_string(key).unwrap_or_else(|_| format!("\"{key}\""))
                ));
            }
        };
        data.insert(key.clone(), decision);
    }
    Ok(data)
}

pub fn read_trust_file(path: &str) -> Result<TrustFile, String> {
    match read_trust_text(path)? {
        Some(text) => parse_trust_file(path, &text),
        None => Ok(TrustFile::new()),
    }
}

const MAX_CACHED_TRUST_CHARS: usize = 256 * 1024;

struct DecodedTrustFile {
    path: String,
    text: String,
    data: Arc<TrustFile>,
}

struct TrustFileCache {
    slot: Mutex<Option<DecodedTrustFile>>,
    #[cfg(test)]
    parses: Mutex<Vec<String>>,
}

impl TrustFileCache {
    const fn new() -> Self {
        Self {
            slot: Mutex::new(None),
            #[cfg(test)]
            parses: Mutex::new(Vec::new()),
        }
    }

    fn decode(&self, path: &str, text: &str) -> Result<Arc<TrustFile>, String> {
        {
            let last = self
                .slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(cached) = last.as_ref()
                && cached.path == path
                && cached.text == text
            {
                return Ok(Arc::clone(&cached.data));
            }
        }
        #[cfg(test)]
        self.parses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(text.to_owned());
        let data = Arc::new(parse_trust_file(path, text)?);
        let mut last = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *last = (text.chars().count() <= MAX_CACHED_TRUST_CHARS).then(|| DecodedTrustFile {
            path: path.to_owned(),
            text: text.to_owned(),
            data: Arc::clone(&data),
        });
        Ok(data)
    }

    #[cfg(test)]
    fn parses_of(&self, text: &str) -> usize {
        self.parses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|logged| logged.as_str() == text)
            .count()
    }
}

static LAST_DECODED: std::sync::LazyLock<Arc<TrustFileCache>> =
    std::sync::LazyLock::new(|| Arc::new(TrustFileCache::new()));

pub fn write_trust_file(path: &str, data: &TrustFile) -> Result<(), String> {
    let mut sorted = serde_json::Map::new();
    for (key, value) in data {
        sorted.insert(key.clone(), value.map(Value::Bool).unwrap_or(Value::Null));
    }
    if let Some(parent) = Path::new(path).parent() {
        create_private_dir_all(parent)
            .map_err(|error| format!("Failed to write trust store {path}: {error}"))?;
    }
    let mut serialized = serde_json::to_string_pretty(&Value::Object(sorted))
        .map_err(|error| format!("Failed to write trust store {path}: {error}"))?;
    serialized.push('\n');
    // A crash must not leave half a store, and a linked store stays a link.
    replace_file(Path::new(path), serialized.as_bytes(), None)
        .map_err(|error| format!("Failed to write trust store {path}: {error}"))
}

/// Creates `dir` and its missing parents 0700 whatever the umask: the trust store can be the first write under a fresh
/// agent dir, which the RPC host takes as its key root and refuses when group-writable (senpi#6560). The mode applies
/// only to directories this call creates.
fn create_private_dir_all(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

pub fn with_trust_file_lock<T>(path: &str, action: impl FnOnce() -> T) -> Result<T, String> {
    if let Some(parent) = Path::new(path).parent() {
        let _ = create_private_dir_all(parent);
    }
    let _guard = acquire_lock_sync(path, FILE_STORAGE_SYNC_LOCK_BUDGET_MS)
        .map_err(|error| error.message())?;
    Ok(action())
}

/// Claude Code's MCP file name: in the project root and in the project's `.claude` folder it declares servers the MCP
/// loader starts, so either one asks for a trust decision whatever the user's `importConfigs` says.
pub const CLAUDE_MCP_FILE: &str = ".mcp.json";

/// True when cwd has project-local resources that must be gated by project trust.
pub fn has_trust_requiring_project_resources(cwd: &str, home_dir: Option<&str>) -> bool {
    has_trust_requiring_project_resources_for_agent_dir(cwd, home_dir, None)
}

/// `hasTrustRequiringProjectResources(cwd, agentDir)` over [`list_trust_gated_project_content`]: `None` uses the
/// process agent dir.
pub fn has_trust_requiring_project_resources_for_agent_dir(
    cwd: &str,
    home_dir: Option<&str>,
    agent_dir: Option<&str>,
) -> bool {
    let agent_dir = agent_dir
        .filter(|dir| !dir.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(crate::config::get_agent_dir);
    !list_trust_gated_project_content(cwd, &agent_dir, home_dir).is_empty()
}

/// The config folder names the trust check walks: the active brand folder plus the legacy ones
/// (senpi `projectConfigDirNames`).
fn project_config_dir_names() -> Vec<String> {
    let mut names = vec![config_dir_name()];
    for name in TRUST_GATED_LEGACY_CONFIG_DIRS {
        if !names.iter().any(|existing| existing == name) {
            names.push(name.to_owned());
        }
    }
    names
}

/// True when `dir` (canonical) is the user's home or a folder above it: never a project (senpi
/// `isHomeOrAboveDir`).
fn is_home_or_above_dir(dir: &str, home_dir: &str) -> bool {
    dir == home_dir || Path::new(home_dir).starts_with(Path::new(dir))
}

/// Every project path whose content asks for a trust decision, sorted (senpi
/// `listTrustGatedProjectContent`).
///
/// The cwd's config folders are checked for [`TRUST_GATED_PROJECT_FILES`] and
/// [`TRUST_GATED_PROJECT_DIRECTORIES`], the nearest ancestor config folder for its settings file (the same
/// source the settings manager reads), Claude Code's project `.claude/commands` and `.claude/skills` folders,
/// the project's `.mcp.json` and `.claude/.mcp.json` (whatever the agent dir's MCP settings import), and, from
/// the cwd up to (excluding) home, every `.agents/skills` and `node_modules/.bin` folder. The home folder
/// itself and folders above it are never a project, so none of those checks fire for them.
///
/// `agent_dir` locates the user settings file the project settings source is resolved against.
pub fn list_trust_gated_project_content(
    cwd: &str,
    agent_dir: &str,
    home_dir: Option<&str>,
) -> Vec<String> {
    let home = home_dir
        .map(str::to_owned)
        .unwrap_or_else(crate::config::home_dir);
    let home_dir = canonicalize_path(&resolve(&home));
    let current_dir = canonicalize_path(&resolve(cwd));
    let mut found: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    if !is_home_or_above_dir(&current_dir, &home_dir) {
        // The nearest ancestor settings file is what the settings manager loads, so it gates too.
        if let Some(source) = crate::settings_manager::resolve_settings_source(
            &current_dir,
            agent_dir,
            crate::settings_manager::SettingsScope::Project,
            &home_dir,
        ) {
            found.insert(source.path);
        }
        for config_dir_name in project_config_dir_names() {
            let config_dir = Path::new(&current_dir).join(&config_dir_name);
            for name in TRUST_GATED_PROJECT_FILES {
                let path = config_dir.join(name);
                if path.exists() {
                    found.insert(path.to_string_lossy().into_owned());
                }
            }
            for name in TRUST_GATED_PROJECT_DIRECTORIES {
                let path = config_dir.join(name);
                if path.exists() {
                    found.insert(path.to_string_lossy().into_owned());
                }
            }
        }
        // Claude Code project commands and skills become prompts, and its MCP files declare
        // servers that mhc starts, so they need the trust prompt too. In the home directory they
        // are the user's own Claude files, not a project's.
        // SAFETY-DIVERGENCE(packages/coding-agent/src/core/trust-requiring-resources.ts): upstream
        // looks for project resources only inside the config folders, so a checkout holding only a
        // `.mcp.json` or `.claude/.mcp.json` is trusted by default; mhc asks.
        let claude_dir = Path::new(&current_dir).join(".claude");
        for entry in ["commands", "skills"] {
            let path = claude_dir.join(entry);
            if path.is_dir() {
                found.insert(path.to_string_lossy().into_owned());
            }
        }
        for path in [
            Path::new(&current_dir).join(CLAUDE_MCP_FILE),
            claude_dir.join(CLAUDE_MCP_FILE),
        ] {
            if path.is_file() {
                found.insert(path.to_string_lossy().into_owned());
            }
        }
    }

    let mut current_dir = current_dir;
    loop {
        if is_home_or_above_dir(&current_dir, &home_dir) {
            break;
        }
        let agents_skills_dir = Path::new(&current_dir)
            .join(".agents")
            .join("skills")
            .to_string_lossy()
            .into_owned();
        if Path::new(&agents_skills_dir).exists() {
            found.insert(agents_skills_dir);
        }
        // SAFETY-DIVERGENCE(packages/coding-agent/src/core/trust-requiring-resources.ts): senpi has
        // no project agent definitions. mhc's task tool reads the nearest `<config dir>/agents` of
        // cwd or a parent folder, and an agent's tool list and prompt decide what a delegated agent
        // may do, so such a folder needs a trust decision too. In the home directory it is the
        // user's own, not a project's.
        let project_agents_dir = Path::new(&current_dir)
            .join(config_dir_name())
            .join("agents");
        if project_agents_dir.is_dir() {
            found.insert(project_agents_dir.to_string_lossy().into_owned());
        }
        // SAFETY-DIVERGENCE(packages/coding-agent/src/core/trust-requiring-resources.ts): upstream
        // asks for trust only for project config resources and `.agents/skills`, so a checkout that
        // holds only a `node_modules/.bin` is trusted by default; mhc asks, because language servers
        // and formatters run programs from it. The walk stops below home, so the home directory's
        // own `node_modules/.bin` (the user's) is never a project resource.
        let bin_dir = Path::new(&current_dir).join("node_modules").join(".bin");
        if bin_dir.is_dir() {
            found.insert(bin_dir.to_string_lossy().into_owned());
        }
        match parent_dir(&current_dir) {
            Some(parent) => current_dir = parent,
            None => break,
        }
    }

    found.into_iter().collect()
}

pub struct ProjectTrustStore {
    trust_path: String,
    cache: Arc<TrustFileCache>,
}

impl ProjectTrustStore {
    pub fn new(agent_dir: &str) -> Self {
        Self::with_cache(agent_dir, Arc::clone(&LAST_DECODED))
    }

    fn with_cache(agent_dir: &str, cache: Arc<TrustFileCache>) -> Self {
        Self {
            trust_path: Path::new(&resolve(agent_dir))
                .join("trust.json")
                .to_string_lossy()
                .into_owned(),
            cache,
        }
    }

    pub fn trust_path(&self) -> &str {
        &self.trust_path
    }

    pub fn get(&self, cwd: &str) -> Result<ProjectTrustDecision, String> {
        Ok(self.get_entry(cwd)?.map(|entry| entry.decision))
    }

    pub fn get_entry(&self, cwd: &str) -> Result<Option<ProjectTrustStoreEntry>, String> {
        // A store whose agent directory does not exist was never written and holds no decision; reading it creates
        // nothing, where taking the lock would create the agent directory (senpi#8324).
        if Path::new(&self.trust_path)
            .parent()
            .is_some_and(|agent_dir| !agent_dir.is_dir())
        {
            return Ok(None);
        }
        let lock_path = self.trust_path.clone();
        let trust_path = self.trust_path.clone();
        let cache = Arc::clone(&self.cache);
        let cwd = cwd.to_owned();
        with_trust_file_lock(&lock_path, move || {
            let data = match read_trust_text(&trust_path)? {
                Some(text) => Some(cache.decode(&trust_path, &text)?),
                None => None,
            };
            Ok(data
                .as_deref()
                .and_then(|data| find_nearest_trust_entry(data, &cwd)))
        })?
    }

    pub fn set(&self, cwd: &str, decision: ProjectTrustDecision) -> Result<(), String> {
        self.set_many(&[ProjectTrustUpdate {
            path: cwd.to_owned(),
            decision,
        }])
    }

    pub fn set_many(&self, decisions: &[ProjectTrustUpdate]) -> Result<(), String> {
        let lock_path = self.trust_path.clone();
        let trust_path = self.trust_path.clone();
        let decisions = decisions.to_vec();
        with_trust_file_lock(&lock_path, move || {
            let mut data = match read_trust_text(&trust_path)? {
                Some(text) => parse_trust_file(&trust_path, &text)?,
                None => TrustFile::new(),
            };
            for update in &decisions {
                let key = normalize_cwd(&update.path);
                match update.decision {
                    None => {
                        data.remove(&key);
                    }
                    Some(decision) => {
                        data.insert(key, Some(decision));
                    }
                }
            }
            write_trust_file(&trust_path, &data)
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_decisions_and_inherits_from_parent_directories() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let agent_dir = tmp.path().join("agent").to_string_lossy().into_owned();
        let parent_dir = tmp.path().join("trusted-parent");
        let child_dir = parent_dir.join("project");
        std::fs::create_dir_all(&child_dir).expect("mkdir");
        let store = ProjectTrustStore::new(&agent_dir);
        let parent = parent_dir.to_string_lossy().into_owned();
        let child = child_dir.to_string_lossy().into_owned();

        assert_eq!(store.get(&child).expect("get"), None);
        store.set(&parent, Some(true)).expect("set");
        assert_eq!(store.get(&child).expect("get"), Some(true));
        store.set(&child, Some(false)).expect("set");
        assert_eq!(store.get(&child).expect("get"), Some(false));
        store.set(&child, None).expect("set");
        assert_eq!(store.get(&child).expect("get"), Some(true));
    }

    #[test]
    fn trust_file_is_written_sorted_with_two_space_indent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("trust.json");
        let path = path.to_string_lossy().into_owned();
        let mut data = TrustFile::new();
        data.insert("/b".to_owned(), Some(true));
        data.insert("/a".to_owned(), None);
        write_trust_file(&path, &data).expect("write");
        let content = std::fs::read_to_string(&path).expect("read");
        assert_eq!(content, "{\n  \"/a\": null,\n  \"/b\": true\n}\n");
        assert_eq!(read_trust_file(&path).expect("read"), data);
    }

    #[test]
    fn a_trust_store_that_is_not_text_is_never_replaced() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = ProjectTrustStore::new(&tmp.path().to_string_lossy());
        let damaged = b"{\"/a\": true, \"/\xff\": true}";
        std::fs::write(store.trust_path(), damaged).expect("write");
        store.get("/a").expect_err("unreadable");
        store.set("/b", Some(true)).expect_err("refused");
        assert_eq!(std::fs::read(store.trust_path()).expect("read"), damaged);
    }

    #[test]
    fn a_marked_trust_store_is_read() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("trust.json");
        let text = "\u{feff}{\"/a\": true}";
        let expected = TrustFile::from([("/a".to_owned(), Some(true))]);
        for bytes in [
            text.as_bytes().to_vec(),
            text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
        ] {
            std::fs::write(&path, bytes).expect("write");
            assert_eq!(
                read_trust_file(&path.to_string_lossy()).expect("read"),
                expected
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_trust_file_is_replaced_whole_behind_its_link() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("dotfiles.json");
        std::fs::write(&target, "{}").expect("write");
        let link = tmp.path().join("trust.json");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        // A reader that opened the store before the write keeps the complete old document.
        let reader = std::fs::File::open(&link).expect("open");
        let data = TrustFile::from([("/a".to_owned(), Some(true))]);
        write_trust_file(&link.to_string_lossy(), &data).expect("write");
        assert_eq!(std::io::read_to_string(reader).expect("read"), "{}");
        assert_eq!(std::fs::read_link(&link).expect("still a link"), target);
        assert_eq!(
            read_trust_file(&target.to_string_lossy()).expect("read"),
            data
        );
    }

    #[test]
    fn refuses_a_malformed_trust_store() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("trust.json");
        let path_string = path.to_string_lossy().into_owned();
        std::fs::write(&path, "[]").expect("write");
        assert_eq!(
            read_trust_file(&path_string).expect_err("error"),
            format!("Invalid trust store {path_string}: expected an object")
        );
        std::fs::write(&path, "{\"/x\": 1}").expect("write");
        assert_eq!(
            read_trust_file(&path_string).expect_err("error"),
            format!(
                "Invalid trust store {path_string}: value for \"/x\" must be true, false, or null"
            )
        );
        std::fs::write(&path, "{oops").expect("write");
        assert!(
            read_trust_file(&path_string)
                .expect_err("error")
                .starts_with(&format!("Failed to read trust store {path_string}: "))
        );
    }

    #[test]
    fn trust_options_include_the_parent_and_session_only_entries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).expect("mkdir");
        let project = project.to_string_lossy().into_owned();
        let options = get_project_trust_options(&project, false);
        assert_eq!(options.len(), 3);
        assert_eq!(options[0].label, "Trust");
        assert!(options[1].label.starts_with("Trust parent folder ("));
        assert_eq!(options[1].updates.len(), 2);
        assert_eq!(options[1].updates[1].decision, None);
        assert_eq!(options[2].label, "Do not trust");
        let with_session = get_project_trust_options(&project, true);
        assert_eq!(with_session.len(), 5);
        assert_eq!(with_session[2].label, "Trust (this session only)");
        assert!(with_session[2].updates.is_empty());
        assert_eq!(with_session[4].label, "Do not trust (this session only)");
    }

    #[test]
    fn detects_trust_requiring_project_resources() {
        let tmp = crate::test_support::isolated_tempdir();
        let home = tmp.path().to_string_lossy().into_owned();
        let cwd = tmp.path().join("project");
        std::fs::create_dir_all(&cwd).expect("mkdir");
        let cwd = cwd.to_string_lossy().into_owned();
        std::fs::create_dir_all(tmp.path().join(".omo/agent")).expect("mkdir");
        std::fs::create_dir_all(tmp.path().join(".agents/skills")).expect("mkdir");
        assert!(!has_trust_requiring_project_resources(&home, Some(&home)));
        assert!(!has_trust_requiring_project_resources(&cwd, Some(&home)));

        // The home folder itself is never a project (senpi `isHomeOrAboveDir`), and the settings walk stops below
        // home (senpi `projectSettingsDirectory`): a settings file in home's own config folder gates neither home nor
        // a project inside it.
        std::fs::write(tmp.path().join(".omo/settings.json"), "{}").expect("write");
        assert!(!has_trust_requiring_project_resources(&home, Some(&home)));
        assert!(!has_trust_requiring_project_resources(&cwd, Some(&home)));
        std::fs::remove_file(tmp.path().join(".omo/settings.json")).expect("remove");

        std::fs::create_dir_all(std::path::Path::new(&cwd).join(".omo")).expect("mkdir");
        assert!(!has_trust_requiring_project_resources(&cwd, Some(&home)));
        std::fs::write(std::path::Path::new(&cwd).join(".omo/settings.json"), "{}").expect("write");
        assert!(has_trust_requiring_project_resources(&cwd, Some(&home)));
        std::fs::remove_dir_all(std::path::Path::new(&cwd).join(".omo")).expect("remove");

        std::fs::write(std::path::Path::new(&cwd).join("AGENTS.md"), "x").expect("write");
        assert!(!has_trust_requiring_project_resources(&cwd, Some(&home)));
        std::fs::remove_file(std::path::Path::new(&cwd).join("AGENTS.md")).expect("remove");

        std::fs::create_dir_all(std::path::Path::new(&cwd).join(".agents/skills")).expect("mkdir");
        assert!(has_trust_requiring_project_resources(&cwd, Some(&home)));
    }

    // RevSecurity #3: a project whose only config is an LSP remap must not be trusted by default.
    #[test]
    fn a_project_lsp_config_requires_trust() {
        let tmp = crate::test_support::isolated_tempdir();
        let home = tmp.path().to_string_lossy().into_owned();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).expect("mkdir");
        let cwd = project.to_string_lossy().into_owned();
        assert!(!has_trust_requiring_project_resources(&cwd, Some(&home)));

        for dir in [".omo", ".pi"] {
            std::fs::create_dir_all(project.join(dir)).expect("mkdir");
            std::fs::write(project.join(dir).join("lsp-client.json"), "{}").expect("write");
            assert!(
                has_trust_requiring_project_resources(&cwd, Some(&home)),
                "{dir}"
            );
            std::fs::remove_dir_all(project.join(dir)).expect("remove");
        }
    }

    /// What a clean project folder reports once `relative` (a file, or a folder when it ends in `/`) exists in it.
    fn gated_with(relative: &str) -> Vec<String> {
        let tmp = crate::test_support::isolated_tempdir();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".omo/agent");
        let cwd = tmp.path().join("proj");
        std::fs::create_dir_all(&agent_dir).expect("mkdir");
        std::fs::create_dir_all(&cwd).expect("mkdir");
        let path = cwd.join(relative);
        if relative.ends_with('/') {
            std::fs::create_dir_all(&path).expect("mkdir");
        } else {
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(&path, "{}").expect("write");
        }
        list_trust_gated_project_content(
            &cwd.to_string_lossy(),
            &agent_dir.to_string_lossy(),
            Some(&home.to_string_lossy()),
        )
    }

    // The settings manager prefers settings.jsonc, so it is gated like settings.json.
    #[test]
    fn a_settings_jsonc_only_folder_asks_for_trust() {
        let found = gated_with(".omo/settings.jsonc");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].ends_with("settings.jsonc"), "{found:?}");
    }

    #[test]
    fn an_mcp_json_only_folder_asks_for_trust() {
        let found = gated_with(".omo/mcp.json");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].ends_with("mcp.json"), "{found:?}");
    }

    #[test]
    fn a_hooks_json_only_folder_asks_for_trust() {
        let found = gated_with(".omo/hooks.json");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].ends_with("hooks.json"), "{found:?}");
    }

    #[test]
    fn a_loop_md_only_folder_asks_for_trust() {
        let found = gated_with(".omo/loop.md");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].ends_with("loop.md"), "{found:?}");
    }

    #[test]
    fn project_agents_require_trust_but_the_home_folder_s_do_not() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home_path = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        let work = repo.join("src");
        std::fs::create_dir_all(&home_path).expect("mkdir");
        std::fs::create_dir_all(&work).expect("mkdir");
        let home = home_path.to_string_lossy().into_owned();
        let cwd = work.to_string_lossy().into_owned();
        let config_dir = config_dir_name();
        assert!(!has_trust_requiring_project_resources(&cwd, Some(&home)));

        // A parent folder's agent definitions are a project's: they need a trust decision.
        std::fs::create_dir_all(repo.join(&config_dir).join("agents")).expect("mkdir");
        assert!(has_trust_requiring_project_resources(&cwd, Some(&home)));
        std::fs::remove_dir_all(repo.join(&config_dir)).expect("remove");

        // The agent definitions of the home folder itself are the user's own.
        let below_home = home_path.join("proj");
        std::fs::create_dir_all(&below_home).expect("mkdir");
        std::fs::create_dir_all(home_path.join(&config_dir).join("agents")).expect("mkdir");
        assert!(!has_trust_requiring_project_resources(
            &below_home.to_string_lossy(),
            Some(&home)
        ));
    }

    #[test]
    fn a_permissions_approved_only_folder_asks_for_trust() {
        let found = gated_with(".omo/permissions-approved.jsonl");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].ends_with("permissions-approved.jsonl"),
            "{found:?}"
        );
    }

    // The legacy config dirs (`.pi`, `.senpi`) gate the same files and folders as the current one.
    #[test]
    fn legacy_config_dirs_gate_the_same_content() {
        for relative in [
            ".pi/settings.json",
            ".senpi/settings.json",
            ".pi/mcp.json",
            ".senpi/codemode.json",
            ".pi/loop.md",
            ".senpi/permissions-approved.jsonl",
        ] {
            let found = gated_with(relative);
            let expected = std::path::Path::new(relative);
            assert!(
                found
                    .iter()
                    .any(|path| std::path::Path::new(path).ends_with(expected)),
                "{relative}: {found:?}"
            );
        }
        for relative in [
            ".pi/skills/",
            ".senpi/extensions/",
            ".pi/prompts/",
            ".senpi/themes/",
        ] {
            let found = gated_with(relative);
            let expected = std::path::Path::new(relative.trim_end_matches('/'));
            assert!(
                found
                    .iter()
                    .any(|path| std::path::Path::new(path).ends_with(expected)),
                "{relative}: {found:?}"
            );
        }
    }

    // mhc divergence: a checkout that ships only `node_modules/.bin` asks for trust, because
    // language servers and formatters run programs from it.
    #[test]
    fn a_node_modules_bin_asks_for_trust_but_the_home_dirs_own_does_not() {
        let tmp = crate::test_support::isolated_tempdir();
        let home = tmp.path().join("home");
        let project = tmp.path().join("proj");
        let cwd = project.join("pkg");
        std::fs::create_dir_all(&cwd).expect("mkdir");
        std::fs::create_dir_all(home.join("node_modules/.bin")).expect("mkdir");
        let home_string = home.to_string_lossy().into_owned();
        let cwd_string = cwd.to_string_lossy().into_owned();
        // The home directory's own bin folder is the user's, not a project's.
        assert!(!has_trust_requiring_project_resources(
            &home_string,
            Some(&home_string)
        ));
        assert!(!has_trust_requiring_project_resources(
            &cwd_string,
            Some(&home_string)
        ));

        // A bin folder in any folder below home gates its children, not just the cwd itself.
        std::fs::create_dir_all(project.join("node_modules/.bin")).expect("mkdir");
        assert!(has_trust_requiring_project_resources(
            &cwd_string,
            Some(&home_string)
        ));
    }

    #[test]
    fn a_codemode_json_only_folder_asks_for_trust() {
        let found = gated_with(".omo/codemode.json");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].ends_with("codemode.json"), "{found:?}");
    }

    #[test]
    fn a_skills_directory_only_folder_asks_for_trust() {
        let found = gated_with(".omo/skills/");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].ends_with("skills"), "{found:?}");
    }

    #[test]
    fn an_ancestor_settings_file_gates_a_clean_child_folder() {
        let tmp = crate::test_support::isolated_tempdir();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".omo/agent");
        // The ancestor is below home, so the settings walk still reads it for the child.
        let project = tmp.path().join("proj");
        let cwd = project.join("a/b");
        std::fs::create_dir_all(&agent_dir).expect("mkdir");
        std::fs::create_dir_all(&cwd).expect("mkdir");
        std::fs::create_dir_all(project.join(".omo")).expect("mkdir");
        std::fs::write(project.join(".omo/settings.json"), "{}").expect("write");
        let found = list_trust_gated_project_content(
            &cwd.to_string_lossy(),
            &agent_dir.to_string_lossy(),
            Some(&home.to_string_lossy()),
        );
        // Compared by trailing components: the list holds canonical paths, which on Windows expand the temp root's
        // short (8.3) name.
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            std::path::Path::new(&found[0]).ends_with(
                std::path::Path::new("proj")
                    .join(".omo")
                    .join("settings.json")
            ),
            "{found:?}"
        );
    }

    #[test]
    fn a_root_mcp_json_gates_whatever_the_agent_dir_imports() {
        let tmp = crate::test_support::isolated_tempdir();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".omo/agent");
        let cwd = tmp.path().join("proj");
        std::fs::create_dir_all(&agent_dir).expect("mkdir");
        std::fs::create_dir_all(&cwd).expect("mkdir");
        std::fs::write(cwd.join(CLAUDE_MCP_FILE), "{}").expect("write");
        let cwd_string = cwd.to_string_lossy().into_owned();
        let agent_string = agent_dir.to_string_lossy().into_owned();
        let home_string = home.to_string_lossy().into_owned();
        // The root .mcp.json gates on its own (SAFETY-DIVERGENCE), even with no mcp.json in the
        // agent dir to import it.
        let found =
            list_trust_gated_project_content(&cwd_string, &agent_string, Some(&home_string));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            std::path::Path::new(&found[0]).ends_with(".mcp.json"),
            "{found:?}"
        );
        std::fs::write(
            agent_dir.join("mcp.json"),
            r#"{"settings":{"importConfigs":["claude"]}}"#,
        )
        .expect("write");
        let found =
            list_trust_gated_project_content(&cwd_string, &agent_string, Some(&home_string));
        // The root .mcp.json is reported either way and only once.
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            std::path::Path::new(&found[0])
                .ends_with(std::path::Path::new("proj").join(CLAUDE_MCP_FILE)),
            "{found:?}"
        );
        // An import list without "claude" changes nothing either.
        std::fs::write(
            agent_dir.join("mcp.json"),
            r#"{"settings":{"importConfigs":["cursor"]}}"#,
        )
        .expect("write");
        assert_eq!(
            list_trust_gated_project_content(&cwd_string, &agent_string, Some(&home_string)).len(),
            1
        );
    }

    #[test]
    fn project_hooks_mcp_and_websearch_files_ask_for_a_trust_decision() {
        for entry in [
            "hooks.json",
            "hooks-state.json",
            "mcp.json",
            "websearch.json",
        ] {
            let tmp = crate::test_support::isolated_tempdir();
            let home = tmp.path().join("home");
            let cwd = tmp.path().join("project");
            std::fs::create_dir_all(&home).expect("mkdir");
            std::fs::create_dir_all(cwd.join(config_dir_name())).expect("mkdir");
            let home = home.to_string_lossy().into_owned();
            let cwd_text = cwd.to_string_lossy().into_owned();
            assert!(!has_trust_requiring_project_resources(
                &cwd_text,
                Some(&home)
            ));
            std::fs::write(cwd.join(config_dir_name()).join(entry), "{}").expect("write");
            assert!(
                has_trust_requiring_project_resources(&cwd_text, Some(&home)),
                "{entry} asks for a decision"
            );
        }
    }

    #[test]
    fn a_root_mcp_json_asks_whatever_the_user_imports() {
        let tmp = crate::test_support::isolated_tempdir();
        let home = tmp.path().join("home");
        let agent = tmp.path().join("agent");
        let cwd = tmp.path().join("project");
        std::fs::create_dir_all(&home).expect("mkdir");
        std::fs::create_dir_all(&agent).expect("mkdir");
        std::fs::create_dir_all(&cwd).expect("mkdir");
        std::fs::write(cwd.join(".mcp.json"), "{\"mcpServers\":{}}").expect("write");
        let home = home.to_string_lossy().into_owned();
        let agent_text = agent.to_string_lossy().into_owned();
        let cwd = cwd.to_string_lossy().into_owned();
        let asks = || {
            has_trust_requiring_project_resources_for_agent_dir(
                &cwd,
                Some(&home),
                Some(&agent_text),
            )
        };

        // The root `.mcp.json` gates whatever the MCP settings say.
        assert!(asks(), "the root .mcp.json is a project resource");
        std::fs::write(
            agent.join("mcp.json"),
            "{\"settings\":{\"importConfigs\":[]}}",
        )
        .expect("write");
        assert!(
            asks(),
            "the root .mcp.json gates with an empty import list too"
        );
        std::fs::write(
            agent.join("mcp.json"),
            "{\"settings\":{\"importConfigs\":[\"claude\"]}}",
        )
        .expect("write");
        assert!(
            asks(),
            "the root .mcp.json still asks once Claude is imported"
        );
        // The MCP loader rejects an importConfigs entry other than "claude" (maho-ext-mcp config.rs), so a mixed list
        // leaves the whole mcp.json invalid and imports nothing.
        std::fs::write(
            agent.join("mcp.json"),
            "{\"settings\":{\"importConfigs\":[\"claude\",\"cursor\"]}}",
        )
        .expect("write");
        assert!(
            asks(),
            "the root .mcp.json gates with a mixed import list too"
        );
    }

    // A project's MCP config declares servers that mhc starts: the product's `mcp.json`, the legacy
    // `.pi/mcp.json` and Claude Code's project files must not leave a project trusted by default.
    #[test]
    fn a_project_mcp_config_requires_trust() {
        let tmp = crate::test_support::isolated_tempdir();
        let home = tmp.path().to_string_lossy().into_owned();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).expect("mkdir");
        let cwd = project.to_string_lossy().into_owned();
        assert!(!has_trust_requiring_project_resources(&cwd, Some(&home)));

        for file in [
            ".omo/mcp.json",
            ".pi/mcp.json",
            ".mcp.json",
            ".claude/.mcp.json",
        ] {
            let path = project.join(file);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(&path, "{}").expect("write");
            assert!(
                has_trust_requiring_project_resources(&cwd, Some(&home)),
                "{file}"
            );
            std::fs::remove_file(&path).expect("remove");
            assert!(
                !has_trust_requiring_project_resources(&cwd, Some(&home)),
                "{file} removed"
            );
        }
    }

    #[test]
    fn the_home_directorys_own_claude_mcp_files_do_not_require_trust() {
        // Given a home directory with the user's own `.mcp.json` and `.claude/.mcp.json`
        let tmp = crate::test_support::isolated_tempdir();
        let home = tmp.path().to_string_lossy().into_owned();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).expect("mkdir");
        std::fs::create_dir_all(tmp.path().join(".claude")).expect("mkdir");
        std::fs::write(tmp.path().join(".mcp.json"), "{}").expect("write");
        std::fs::write(tmp.path().join(".claude/.mcp.json"), "{}").expect("write");
        let cwd = project.to_string_lossy().into_owned();

        // Then they are no project resource, neither for the home directory nor for a project below
        assert!(!has_trust_requiring_project_resources(&home, Some(&home)));
        assert!(!has_trust_requiring_project_resources(&cwd, Some(&home)));

        // But the project's own `.mcp.json` still is
        std::fs::write(project.join(".mcp.json"), "{}").expect("write");
        assert!(has_trust_requiring_project_resources(&cwd, Some(&home)));
    }

    // senpi checks the legacy `.pi` folder for every resource it checks in the product's own config
    // folder, not just for the LSP config.
    #[test]
    fn every_trust_requiring_config_resource_counts_in_the_legacy_pi_folder_too() {
        let tmp = crate::test_support::isolated_tempdir();
        let home = tmp.path().to_string_lossy().into_owned();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).expect("mkdir");
        let cwd = project.to_string_lossy().into_owned();
        assert!(!has_trust_requiring_project_resources(&cwd, Some(&home)));

        for dir in [".omo", ".pi"] {
            let config_dir = project.join(dir);
            for entry in TRUST_GATED_PROJECT_FILES {
                std::fs::create_dir_all(&config_dir).expect("mkdir");
                std::fs::write(config_dir.join(entry), "{}").expect("write");
                assert!(
                    has_trust_requiring_project_resources(&cwd, Some(&home)),
                    "{dir}/{entry}"
                );
                std::fs::remove_dir_all(&config_dir).expect("remove");
                assert!(
                    !has_trust_requiring_project_resources(&cwd, Some(&home)),
                    "{dir}/{entry} removed"
                );
            }
            for entry in TRUST_GATED_PROJECT_DIRECTORIES {
                std::fs::create_dir_all(config_dir.join(entry)).expect("mkdir");
                assert!(
                    has_trust_requiring_project_resources(&cwd, Some(&home)),
                    "{dir}/{entry}/"
                );
                std::fs::remove_dir_all(&config_dir).expect("remove");
                assert!(
                    !has_trust_requiring_project_resources(&cwd, Some(&home)),
                    "{dir}/{entry}/ removed"
                );
            }
        }
    }

    // Claude Code's project commands and skills become prompts, so a project holding either asks
    // for a trust decision; the home directory's own `~/.claude/{commands,skills}` are the user's
    // and gate neither the home directory nor a project below it.
    #[test]
    fn project_claude_commands_and_skills_require_trust_but_the_home_directorys_own_do_not() {
        let tmp = crate::test_support::isolated_tempdir();
        let home = tmp.path().to_string_lossy().into_owned();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).expect("mkdir");
        for entry in ["commands", "skills"] {
            std::fs::create_dir_all(tmp.path().join(".claude").join(entry)).expect("mkdir");
        }
        let cwd = project.to_string_lossy().into_owned();
        assert!(!has_trust_requiring_project_resources(&home, Some(&home)));
        assert!(!has_trust_requiring_project_resources(&cwd, Some(&home)));

        for entry in ["commands", "skills"] {
            let path = project.join(".claude").join(entry);
            std::fs::create_dir_all(&path).expect("mkdir");
            assert!(
                has_trust_requiring_project_resources(&cwd, Some(&home)),
                ".claude/{entry}"
            );
            std::fs::remove_dir_all(&path).expect("remove");
            assert!(
                !has_trust_requiring_project_resources(&cwd, Some(&home)),
                ".claude/{entry} removed"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn saving_a_decision_creates_the_agent_directory_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let agent_dir = tmp.path().join("fresh").join("agent");
        let store = ProjectTrustStore::new(&agent_dir.to_string_lossy());
        store
            .set(&tmp.path().to_string_lossy(), Some(true))
            .expect("set");
        let mode = std::fs::metadata(&agent_dir)
            .expect("agent dir")
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "no group or other bits: {mode:o}");
    }

    #[test]
    fn reading_a_store_that_was_never_written_creates_no_agent_directory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let agent_dir = tmp.path().join("agent");
        let store = ProjectTrustStore::new(&agent_dir.to_string_lossy());
        assert_eq!(store.get(&tmp.path().to_string_lossy()).expect("get"), None);
        assert!(!agent_dir.exists());
    }

    #[test]
    fn an_unresolvable_workspace_path_is_not_trusted_by_a_raw_spelling() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let agent_dir = tmp.path().join("agent").to_string_lossy().into_owned();
        let store = ProjectTrustStore::new(&agent_dir);
        let missing = tmp
            .path()
            .join("does-not-exist")
            .to_string_lossy()
            .into_owned();
        store.set(&missing, Some(true)).expect("set");
        assert_eq!(store.get(&missing).expect("get"), Some(true));
        let child = tmp
            .path()
            .join("does-not-exist/child")
            .to_string_lossy()
            .into_owned();
        assert_eq!(store.get(&child).expect("get"), Some(true));
    }

    #[test]
    fn decodes_one_unchanged_store_once_across_fresh_instances() {
        let cache = Arc::new(TrustFileCache::new());
        let tmp = tempfile::tempdir().expect("tempdir");
        let agent_dir = tmp.path().join("agent");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::create_dir_all(&project).expect("project dir");
        let agent_str = agent_dir.to_string_lossy().into_owned();
        let root_key = normalize_cwd(&tmp.path().to_string_lossy());
        let project_key = normalize_cwd(&project.to_string_lossy());
        let store = ProjectTrustStore::with_cache(&agent_str, Arc::clone(&cache));
        let text =
            serde_json::json!({ root_key.clone(): true, project_key: Value::Null }).to_string();
        std::fs::write(store.trust_path(), &text).expect("write");

        assert_eq!(store.get(&root_key).expect("first get"), Some(true));
        assert_eq!(
            ProjectTrustStore::with_cache(&agent_str, Arc::clone(&cache))
                .get_entry(&project.to_string_lossy())
                .expect("second get"),
            Some(ProjectTrustStoreEntry {
                path: root_key,
                decision: true,
            })
        );
        assert_eq!(cache.parses_of(&text), 1);
    }

    #[test]
    fn retains_at_most_one_bounded_store_and_still_validates_oversized_inputs() {
        let cache = Arc::new(TrustFileCache::new());
        let tmp = tempfile::tempdir().expect("tempdir");
        let agent_a = tmp.path().join("agent-a");
        let agent_b = tmp.path().join("agent-b");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&agent_a).expect("agent-a");
        std::fs::create_dir_all(&agent_b).expect("agent-b");
        std::fs::create_dir_all(&project).expect("project");
        let store = ProjectTrustStore::with_cache(&agent_a.to_string_lossy(), Arc::clone(&cache));
        let second = ProjectTrustStore::with_cache(&agent_b.to_string_lossy(), Arc::clone(&cache));
        let project_str = project.to_string_lossy().into_owned();
        let project_key = normalize_cwd(&project_str);
        let mut small = serde_json::json!({ project_key: true }).to_string();
        if small.len() < MAX_CACHED_TRUST_CHARS {
            small.push_str(&" ".repeat(MAX_CACHED_TRUST_CHARS - small.len()));
        }
        let large = format!("{small} ");
        std::fs::write(store.trust_path(), &small).expect("write a");
        std::fs::write(second.trust_path(), &small).expect("write b");

        assert_eq!(store.get(&project_str).expect("1"), Some(true));
        assert_eq!(store.get(&project_str).expect("2"), Some(true));
        assert_eq!(second.get(&project_str).expect("3"), Some(true));
        assert_eq!(store.get(&project_str).expect("4"), Some(true));
        assert_eq!(cache.parses_of(&small), 3);

        std::fs::write(store.trust_path(), &large).expect("write large");
        assert_eq!(store.get(&project_str).expect("large 1"), Some(true));
        assert_eq!(store.get(&project_str).expect("large 2"), Some(true));
        assert_eq!(cache.parses_of(&large), 2);

        std::fs::write(store.trust_path(), format!("{large}!")).expect("write corrupt");
        let err = store.get(&project_str).expect_err("invalid json");
        assert!(err.starts_with("Failed to read trust store "), "{err}");
    }

    #[test]
    fn observes_in_place_revocation_and_never_falls_back_on_errors_or_deletion() {
        let cache = Arc::new(TrustFileCache::new());
        let tmp = tempfile::tempdir().expect("tempdir");
        let agent_dir = tmp.path().join("agent");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&agent_dir).expect("agent");
        std::fs::create_dir_all(&project).expect("project");
        let store = ProjectTrustStore::with_cache(&agent_dir.to_string_lossy(), Arc::clone(&cache));
        let root_key = normalize_cwd(&tmp.path().to_string_lossy());
        let project_str = project.to_string_lossy().into_owned();
        let project_key = normalize_cwd(&project_str);
        let publish = |decision: Value| {
            let text =
                serde_json::json!({ root_key.clone(): false, project_key.clone(): decision })
                    .to_string();
            std::fs::write(store.trust_path(), text).expect("write");
        };

        publish(Value::Bool(true));
        assert_eq!(store.get(&project_str).expect("true"), Some(true));
        publish(Value::Null);
        assert_eq!(store.get(&project_str).expect("null inherits"), Some(false));
        publish(Value::String("true".into()));
        let err1 = store.get(&project_str).expect_err("invalid 1");
        let err2 = store.get(&project_str).expect_err("invalid 2");
        assert!(err1.starts_with("Invalid trust store "), "{err1}");
        assert!(err2.starts_with("Invalid trust store "), "{err2}");
        publish(Value::Bool(false));
        assert_eq!(store.get(&project_str).expect("false"), Some(false));
        std::fs::remove_file(store.trust_path()).expect("remove");
        assert_eq!(store.get(&project_str).expect("deleted"), None);
    }

    #[cfg(unix)]
    #[test]
    fn resolves_the_current_workspace_link_on_every_lookup_of_identical_text() {
        let cache = Arc::new(TrustFileCache::new());
        let tmp = tempfile::tempdir().expect("tempdir");
        let agent_dir = tmp.path().join("agent");
        let target_a = tmp.path().join("target-a");
        let target_b = tmp.path().join("target-b");
        let link = tmp.path().join("workspace-link");
        std::fs::create_dir_all(&agent_dir).expect("agent");
        std::fs::create_dir_all(&target_a).expect("a");
        std::fs::create_dir_all(&target_b).expect("b");
        std::os::unix::fs::symlink(&target_a, &link).expect("symlink a");
        let store = ProjectTrustStore::with_cache(&agent_dir.to_string_lossy(), Arc::clone(&cache));
        let text = serde_json::json!({
            normalize_cwd(&target_a.to_string_lossy()): true,
            normalize_cwd(&target_b.to_string_lossy()): false,
        })
        .to_string();
        std::fs::write(store.trust_path(), &text).expect("write");

        assert_eq!(store.get(&link.to_string_lossy()).expect("a"), Some(true));
        std::fs::remove_file(&link).expect("unlink");
        std::os::unix::fs::symlink(&target_b, &link).expect("symlink b");
        assert_eq!(store.get(&link.to_string_lossy()).expect("b"), Some(false));
        assert_eq!(cache.parses_of(&text), 1);
    }

    #[test]
    fn set_many_parses_private_table_without_mutating_cached_snapshot() {
        let cache = Arc::new(TrustFileCache::new());
        let tmp = tempfile::tempdir().expect("tempdir");
        let agent_dir = tmp.path().join("agent");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&agent_dir).expect("agent");
        std::fs::create_dir_all(&project).expect("project");
        let store = ProjectTrustStore::with_cache(&agent_dir.to_string_lossy(), Arc::clone(&cache));
        let root_key = normalize_cwd(&tmp.path().to_string_lossy());
        let project_str = project.to_string_lossy().into_owned();
        let project_key = normalize_cwd(&project_str);
        let text = serde_json::json!({ root_key: false, project_key: true }).to_string();
        std::fs::write(store.trust_path(), &text).expect("write");

        assert_eq!(store.get(&project_str).expect("cached"), Some(true));
        assert_eq!(cache.parses_of(&text), 1);
        store
            .set_many(&[ProjectTrustUpdate {
                path: project_str.clone(),
                decision: None,
            }])
            .expect("set_many");
        assert_eq!(cache.parses_of(&text), 1);
        assert_eq!(
            ProjectTrustStore::with_cache(&agent_dir.to_string_lossy(), Arc::clone(&cache))
                .get(&project_str)
                .expect("after set_many"),
            Some(false)
        );
    }
}
