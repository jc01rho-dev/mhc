//! Port of senpi builtin/hooks/hook-state-cache.ts: the hook configuration and trust state, cached by file
//! modification time, so `tool_call` and `tool_result` hooks read no file within a turn.

use crate::claude_plugins::{ClaudeLocations, plugin_source_files};
use crate::config_loader::{HookConfigLoaderOptions, load_hook_config_files};
use crate::trust::HookTrustStorageScope;
use crate::trust_state_json::empty_hook_trust_state;
use crate::trust_storage::FileHookStateStorage;
use crate::types::{ExecutableHookHandler, HookTrustState};
use crate::untrusted_project_notice::without_untrusted_project_handlers;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// What a tool hook dispatch needs: the executable handlers and the merged trust state.
pub struct HookSnapshot {
    pub handlers: Vec<ExecutableHookHandler>,
    pub trust: HookTrustState,
}

#[derive(Default)]
struct Inner {
    key: Option<String>,
    snapshot: Option<Arc<HookSnapshot>>,
    turn: Option<Arc<HookSnapshot>>,
    warned_missing: BTreeSet<String>,
}

/// One cache per hooks extension. `begin_turn` pins a snapshot for the turn, `for_tool_event` serves it, and
/// `end_turn` releases it, so the next turn reloads only what changed on disk.
#[derive(Default)]
pub struct HookStateCache {
    inner: Mutex<Inner>,
}

impl HookStateCache {
    fn locked(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Reloads only when a source file, a trust file or the inline settings hooks changed since the last load.
    pub fn refresh_if_changed(
        &self,
        options: &HookConfigLoaderOptions,
        project_trusted: bool,
        warn: &dyn Fn(&str),
    ) -> std::io::Result<Arc<HookSnapshot>> {
        refresh(&mut self.locked(), options, project_trusted, warn)
    }

    pub fn begin_turn(
        &self,
        options: &HookConfigLoaderOptions,
        project_trusted: bool,
        warn: &dyn Fn(&str),
    ) -> std::io::Result<Arc<HookSnapshot>> {
        let mut inner = self.locked();
        let snapshot = refresh(&mut inner, options, project_trusted, warn)?;
        inner.turn = Some(Arc::clone(&snapshot));
        Ok(snapshot)
    }

    /// The turn's snapshot; outside a turn the state is refreshed if its files changed.
    pub fn for_tool_event(
        &self,
        options: &HookConfigLoaderOptions,
        project_trusted: bool,
        warn: &dyn Fn(&str),
    ) -> std::io::Result<Arc<HookSnapshot>> {
        let mut inner = self.locked();
        if let Some(turn) = &inner.turn {
            return Ok(Arc::clone(turn));
        }
        refresh(&mut inner, options, project_trusted, warn)
    }

    pub fn end_turn(&self) {
        self.locked().turn = None;
    }

    pub fn invalidate(&self) {
        let mut inner = self.locked();
        inner.key = None;
        inner.snapshot = None;
        inner.turn = None;
    }
}

fn refresh(
    inner: &mut Inner,
    options: &HookConfigLoaderOptions,
    project_trusted: bool,
    warn: &dyn Fn(&str),
) -> std::io::Result<Arc<HookSnapshot>> {
    let key = fingerprint(options, project_trusted);
    if let (Some(cached), Some(cached_key)) = (&inner.snapshot, &inner.key)
        && *cached_key == key
    {
        return Ok(Arc::clone(cached));
    }
    let (parsed, _held_back) =
        without_untrusted_project_handlers(load_hook_config_files(options), project_trusted);
    let trust = if parsed.executable_handlers.is_empty() {
        empty_hook_trust_state()
    } else {
        let storage =
            FileHookStateStorage::new(Path::new(&options.agent_dir), Path::new(&options.cwd));
        let mut trust = storage.read(HookTrustStorageScope::Global)?;
        if project_trusted {
            trust
                .hooks
                .extend(storage.read(HookTrustStorageScope::Project)?.hooks);
        }
        drop_missing_sources(trust, &mut inner.warned_missing, warn)
    };
    let snapshot = Arc::new(HookSnapshot {
        handlers: parsed.executable_handlers,
        trust,
    });
    inner.key = Some(key);
    inner.snapshot = Some(Arc::clone(&snapshot));
    Ok(snapshot)
}

/// Trust entries whose hook file is gone are ignored, with one warning per missing file.
fn drop_missing_sources(
    mut trust: HookTrustState,
    warned: &mut BTreeSet<String>,
    warn: &dyn Fn(&str),
) -> HookTrustState {
    let mut newly_missing = 0usize;
    trust.hooks.retain(|_, entry| {
        let inline = entry.source_path.starts_with('<') && entry.source_path.ends_with('>');
        if inline || Path::new(&entry.source_path).exists() {
            return true;
        }
        if warned.insert(entry.source_path.clone()) {
            newly_missing += 1;
        }
        false
    });
    if newly_missing > 0 {
        warn(&format!(
            "[hooks] Ignored {newly_missing} trust entry source(s) whose file no longer exists."
        ));
    }
    trust
}

fn stamp(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(metadata) => {
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |elapsed| elapsed.as_nanos());
            format!("{}:{modified}:{}", path.display(), metadata.len())
        }
        Err(_) => format!("{}:missing", path.display()),
    }
}

/// The modification stamps of everything `load_hook_config_files` and the trust files read, plus the inline
/// settings hooks, as one comparable string.
fn fingerprint(options: &HookConfigLoaderOptions, project_trusted: bool) -> String {
    let cwd = Path::new(&options.cwd);
    let storage = FileHookStateStorage::new(Path::new(&options.agent_dir), cwd);
    let claude = ClaudeLocations::from_process_env();
    let paths = |own: &Option<String>, rest: &[String]| -> Vec<PathBuf> {
        own.iter().chain(rest).map(PathBuf::from).collect()
    };
    let mut trust_files = vec![storage.path(HookTrustStorageScope::Global).to_path_buf()];
    if project_trusted {
        trust_files.push(storage.path(HookTrustStorageScope::Project).to_path_buf());
    }
    let groups: [(&str, Vec<PathBuf>); 6] = [
        (
            "global",
            paths(
                &options.global_hooks_path,
                &options.global_hook_source_paths,
            ),
        ),
        (
            "project",
            paths(
                &options.project_hooks_path,
                &options.project_hook_source_paths,
            ),
        ),
        (
            "preSession",
            paths(&None, &options.pre_session_hook_source_paths),
        ),
        ("runtime", paths(&None, &options.runtime_hook_source_paths)),
        ("trust", trust_files),
        (
            "claude",
            [
                claude.user_settings_path(),
                cwd.join(".claude").join("settings.json"),
                cwd.join(".claude").join("settings.local.json"),
            ]
            .into_iter()
            .chain(plugin_source_files(&claude, cwd))
            .collect(),
        ),
    ];
    let mut parts = vec![
        options.agent_dir.clone(),
        options.cwd.clone(),
        project_trusted.to_string(),
    ];
    for (group, files) in &groups {
        parts.push(format!("group:{group}"));
        parts.extend(files.iter().map(|path| stamp(path)));
    }
    if let Some(hooks) = &options.global_settings_hooks {
        parts.push(format!("g:{hooks}"));
    }
    if let Some(hooks) = &options.project_settings_hooks {
        parts.push(format!("p:{hooks}"));
    }
    parts.join("\0")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{HookSourceScope, HookTrustEntry};
    use std::cell::RefCell;

    fn options(dir: &Path) -> HookConfigLoaderOptions {
        HookConfigLoaderOptions {
            cwd: dir.join("project").to_string_lossy().into_owned(),
            agent_dir: dir.to_string_lossy().into_owned(),
            global_hooks_path: Some(dir.join("hooks.json").to_string_lossy().into_owned()),
            ..Default::default()
        }
    }

    fn write_hooks(dir: &Path, groups: usize) {
        let group = |index: usize| {
            serde_json::json!({
                "matcher": "*",
                "hooks": [{"type": "command", "command": format!("true {index}")}]
            })
        };
        let all: Vec<_> = (0..groups).map(group).collect();
        let config = serde_json::json!({"hooks": {"PreToolUse": all}});
        std::fs::write(dir.join("hooks.json"), config.to_string()).expect("write hooks");
    }

    fn silent(_: &str) {}

    #[test]
    fn a_turn_keeps_its_snapshot_until_the_next_turn_reloads_changed_files() {
        // Given
        let dir = tempfile::tempdir().expect("tempdir");
        let options = options(dir.path());
        write_hooks(dir.path(), 1);
        let cache = HookStateCache::default();
        let first = cache
            .begin_turn(&options, true, &silent)
            .expect("first turn")
            .handlers
            .len();
        // When
        write_hooks(dir.path(), 2);
        let during_turn = cache
            .for_tool_event(&options, true, &silent)
            .expect("same turn")
            .handlers
            .len();
        cache.end_turn();
        let next_turn = cache
            .begin_turn(&options, true, &silent)
            .expect("next turn")
            .handlers
            .len();
        // Then
        assert_eq!(during_turn, first);
        assert_eq!(next_turn, first + 1);
    }

    #[test]
    fn an_unchanged_fingerprint_reuses_the_snapshot_and_invalidate_drops_it() {
        // Given
        let dir = tempfile::tempdir().expect("tempdir");
        let options = options(dir.path());
        write_hooks(dir.path(), 1);
        let cache = HookStateCache::default();
        // When
        let first = cache
            .refresh_if_changed(&options, true, &silent)
            .expect("first load");
        let second = cache
            .refresh_if_changed(&options, true, &silent)
            .expect("second load");
        cache.invalidate();
        let third = cache
            .refresh_if_changed(&options, true, &silent)
            .expect("third load");
        // Then
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &third));
    }

    #[test]
    fn trust_entries_without_their_source_file_are_ignored_with_one_warning() {
        // Given
        let dir = tempfile::tempdir().expect("tempdir");
        let present = dir.path().join("present.json");
        std::fs::write(&present, "{}").expect("write source");
        let entry = |source_path: String| HookTrustEntry {
            enabled: true,
            trusted_hash: None,
            scope: HookSourceScope::Global,
            source_path,
            matcher: None,
            command_preview: "true".to_owned(),
            updated_at: String::new(),
        };
        let mut trust = HookTrustState {
            version: 1,
            hooks: Default::default(),
        };
        for (id, path) in [
            ("inline", "<global-settings-hooks>".to_owned()),
            ("present", present.to_string_lossy().into_owned()),
            (
                "gone",
                dir.path().join("gone.json").to_string_lossy().into_owned(),
            ),
        ] {
            trust.hooks.insert(id.to_owned(), entry(path));
        }
        let warnings = RefCell::new(Vec::<String>::new());
        let warn = |message: &str| warnings.borrow_mut().push(message.to_owned());
        let mut warned = BTreeSet::new();
        // When
        let kept = drop_missing_sources(trust.clone(), &mut warned, &warn);
        let again = drop_missing_sources(trust, &mut warned, &warn);
        // Then
        let ids: Vec<&str> = kept.hooks.keys().map(String::as_str).collect();
        assert_eq!(ids, ["inline", "present"]);
        assert_eq!(again.hooks.len(), 2);
        assert_eq!(warnings.borrow().len(), 1);
    }
}
