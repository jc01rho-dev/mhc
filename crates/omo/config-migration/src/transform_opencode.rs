use std::collections::HashSet;

use serde_json::{Map, Value};
use utils::migration::{
    HookRename, agent_name_for, hook_name_mapping, migrate_agent_names, migrate_model_versions,
};

use crate::deep_diff::deep_difference;
use crate::legacy_history::legacy_migration_history;
use crate::record_values::{merge_records, without_legacy_metadata};
use crate::schema_url::OMO_SCHEMA_URL;
use crate::transform_types::{
    ConfigMigrationTransformResult, LoadedLegacyConfigSource, OpenCodeTransformScope,
    TransformOpenCodeSourcesInput,
};
use crate::types::{DiscoveredLegacyConfigSource, LegacyConfigSourceKind};

struct LoadedConfig<'a> {
    metadata: &'a DiscoveredLegacyConfigSource,
    value: Map<String, Value>,
    /// Keys this source dropped as not imported, reported only if it feeds the document.
    not_imported: Vec<String>,
}

/// Legacy top-level keys upstream leaves unimported (`agents` and `categories` overrides moved to the
/// shared base and `[native]` blocks with different shapes, #10139). The fork keeps its own rewrite of
/// these two keys (agent renames and model-version migrations) and imports the rewritten values into
/// the `[opencode]` view instead of reporting them; this list is what the filter imports on top of
/// [`IMPORTABLE_OPENCODE_KEYS`].
pub const OMITTED_LEGACY_OPENCODE_KEYS: [&str; 2] = ["agents", "categories"];

/// Legacy top-level keys the current `[opencode]` view still accepts under the same name
/// (upstream `omo.schema.json` `#/definitions/opencode`), plus `models`, which predates the view
/// schema and has always been carried by this transform. Every other legacy key has no current
/// equivalent and is reported as `not imported: <key>` so no value is dropped silently (#10957).
/// The fork's `[opencode]` block is `record(any())`, so the upstream key list is carried verbatim
/// as the import contract.
pub const IMPORTABLE_OPENCODE_KEYS: [&str; 44] = [
    "agent_definitions",
    "agent_order",
    "auto_update",
    "babysitting",
    "background_task",
    "browser_automation_engine",
    "claude_code",
    "comment_checker",
    "default_mode",
    "default_run_agent",
    "disabled_agents",
    "disabled_commands",
    "disabled_hooks",
    "disabled_mcps",
    "disabled_providers",
    "disabled_skills",
    "disabled_tools",
    "experimental",
    "git_master",
    "goal",
    "hashline_edit",
    "i18n",
    "keyword_detector",
    "mcp_env_allowlist",
    "model_capabilities",
    "model_fallback",
    "models",
    "monitor",
    "new_task_system_enabled",
    "notification",
    "openclaw",
    "ralph_loop",
    "runtime_fallback",
    "sisyphus",
    "sisyphus_agent",
    "skills",
    "start_work",
    "task",
    "team_mode",
    "telemetry",
    "tmux",
    "tui",
    "ulw_execute",
    "websearch",
];

fn replace_disabled_agents(value: &Value) -> Value {
    let Value::Array(entries) = value else {
        return value.clone();
    };
    Value::Array(
        entries
            .iter()
            .map(|entry| match entry {
                Value::String(name) => Value::String(agent_name_for(name)),
                other => other.clone(),
            })
            .collect(),
    )
}

fn replace_disabled_hooks(value: &Value) -> Value {
    let Value::Array(entries) = value else {
        return value.clone();
    };
    Value::Array(
        entries
            .iter()
            .filter_map(|entry| match entry {
                Value::String(name) => match hook_name_mapping(name) {
                    Some(HookRename::Removed) => None,
                    Some(HookRename::Renamed(renamed)) => Some(Value::String(renamed.to_string())),
                    None => Some(entry.clone()),
                },
                other => Some(other.clone()),
            })
            .collect(),
    )
}

/// `task` imports only `allowedProviders` (omo#10378), the one `task` key the `[opencode]` view
/// reads, so a delegation allowlist set in a legacy file is never dropped by the move to omo.json;
/// every other `task.*` key is reported. Fail closed like the loader: a value that is not a list of
/// provider ids carries as `[]`, which allows no provider.
fn import_task(entry: &Value) -> (Map<String, Value>, Vec<String>) {
    let Value::Object(task) = entry else {
        return (Map::new(), vec!["task".to_string()]);
    };
    let not_imported: Vec<String> = task
        .keys()
        .filter(|key| key.as_str() != "allowedProviders")
        .map(|key| format!("task.{key}"))
        .collect();
    let Some(value) = task.get("allowedProviders") else {
        return (Map::new(), not_imported);
    };
    let allowed_providers: Option<Vec<Value>> = match value {
        Value::Array(names) => names
            .iter()
            .map(|name| {
                name.as_str()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(|name| Value::String(name.to_string()))
            })
            .collect(),
        _ => None,
    };
    let mut task_entry = Map::new();
    task_entry.insert(
        "allowedProviders".into(),
        Value::Array(allowed_providers.unwrap_or_default()),
    );
    let mut imported = Map::new();
    imported.insert("task".into(), Value::Object(task_entry));
    (imported, not_imported)
}

fn transform_legacy_keys(
    value: &Map<String, Value>,
    history: &[String],
) -> (Map<String, Value>, Vec<String>) {
    let mut config = without_legacy_metadata(value);
    let applied: HashSet<String> = history.iter().cloned().collect();
    // Fork divergence (pre-f441): legacy agents/categories rewrites (agent renames, model-version
    // migrations) still feed the [opencode] view; upstream f441 dropped them from the view. The
    // rewrites are retained here and the keys stay importable only when rewritten above, so the
    // not-imported reporting matches upstream for keys with no current equivalent.
    if let Some(Value::Object(agents)) = config.get("agents") {
        let named = migrate_agent_names(agents).migrated;
        let migrated = migrate_model_versions(&named, Some(&applied)).migrated;
        config.insert("agents".into(), Value::Object(migrated));
    }
    if let Some(Value::Object(categories)) = config.get("categories") {
        let migrated = migrate_model_versions(categories, Some(&applied)).migrated;
        config.insert("categories".into(), Value::Object(migrated));
    }
    if let Some(omo_agent) = config.shift_remove("omo_agent") {
        config.insert("sisyphus_agent".into(), omo_agent);
    }
    config.shift_remove("lsp");
    let dropped_lsp = value.contains_key("lsp");
    let hashline = match config.get_mut("experimental") {
        Some(Value::Object(experimental)) => experimental
            .shift_remove("hashline_edit")
            .map(|hashline| (hashline, experimental.is_empty())),
        _ => None,
    };
    if let Some((hashline, experimental_empty)) = hashline {
        if !config.contains_key("hashline_edit") {
            config.insert("hashline_edit".into(), hashline);
        }
        if experimental_empty {
            config.shift_remove("experimental");
        }
    }
    if let Some(disabled) = config.get("disabled_agents") {
        let replaced = replace_disabled_agents(disabled);
        config.insert("disabled_agents".into(), replaced);
    }
    if let Some(disabled) = config.get("disabled_hooks") {
        let replaced = replace_disabled_hooks(disabled);
        config.insert("disabled_hooks".into(), replaced);
    }
    let mut imported = Map::new();
    let mut not_imported: Vec<String> = Vec::new();
    for (key, entry) in config {
        if key.as_str() == "task" {
            let (task_imported, task_not_imported) = import_task(&entry);
            imported.extend(task_imported);
            for dropped in task_not_imported {
                if !not_imported.contains(&dropped) {
                    not_imported.push(dropped);
                }
            }
        } else if IMPORTABLE_OPENCODE_KEYS.contains(&key.as_str())
            || OMITTED_LEGACY_OPENCODE_KEYS.contains(&key.as_str())
        {
            imported.insert(key, entry);
        } else if !not_imported.contains(&key) {
            not_imported.push(key);
        }
    }
    if dropped_lsp && !not_imported.iter().any(|key| key == "lsp") {
        not_imported.push("lsp".to_string());
    }
    not_imported.sort();
    (imported, not_imported)
}

fn history_strings(history: &Map<String, Value>, config_path: &str) -> Vec<String> {
    history
        .get(config_path)
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn loaded_configs<'a>(
    discovered: &'a [DiscoveredLegacyConfigSource],
    sources: &[LoadedLegacyConfigSource],
) -> Vec<LoadedConfig<'a>> {
    let history_by_config_path = legacy_migration_history(discovered, sources);
    let mut configs = Vec::new();
    for source in sources {
        let Some(metadata) = discovered
            .iter()
            .rev()
            .find(|candidate| candidate.path == source.path)
        else {
            continue;
        };
        let Value::Object(value) = &source.value else {
            continue;
        };
        if metadata.kind == LegacyConfigSourceKind::MigrationSidecar {
            continue;
        }
        let history = history_strings(&history_by_config_path, &metadata.config_path);
        let (imported, not_imported) = transform_legacy_keys(value, &history);
        configs.push(LoadedConfig {
            metadata,
            value: imported,
            not_imported,
        });
    }
    configs
}

/// `not imported: <key>` diagnostics for exactly the configs this scope feeds into its document:
/// user and profile configs for the user scope, the project's configs for a project scope. A key
/// dropped only by a project source must not leak into the user document's diagnostics.
fn not_imported_diagnostics<'a>(
    configs: impl Iterator<Item = &'a LoadedConfig<'a>>,
) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for config in configs {
        for key in &config.not_imported {
            if !keys.contains(key) {
                keys.push(key.clone());
            }
        }
    }
    keys.sort();
    keys.iter()
        .map(|key| format!("not imported: {key}"))
        .collect()
}

fn merged_configs(configs: &[&LoadedConfig<'_>]) -> Map<String, Value> {
    let mut sorted = configs.to_vec();
    sorted.sort_by_key(|config| std::cmp::Reverse(config.metadata.precedence));
    sorted.into_iter().fold(Map::new(), |merged, config| {
        merge_records(&merged, &config.value)
    })
}

fn document_with_history(
    opencode: Map<String, Value>,
    profiles: Map<String, Value>,
    discovered: &[DiscoveredLegacyConfigSource],
    sources: &[LoadedLegacyConfigSource],
    diagnostics: Vec<String>,
) -> ConfigMigrationTransformResult {
    let history = legacy_migration_history(discovered, sources);
    let mut document = Map::new();
    document.insert("$schema".into(), Value::String(OMO_SCHEMA_URL.into()));
    if !opencode.is_empty() {
        document.insert("[opencode]".into(), Value::Object(opencode));
    }
    if !profiles.is_empty() {
        document.insert("profiles".into(), Value::Object(profiles));
    }
    if !history.is_empty() {
        document.insert("legacy_migrations".into(), Value::Object(history));
    }
    ConfigMigrationTransformResult {
        diagnostics,
        document,
    }
}

fn unique<'a>(values: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen: Vec<&str> = Vec::new();
    for value in values {
        if !seen.contains(&value) {
            seen.push(value);
        }
    }
    seen
}

fn transform_user_sources(
    discovered: &[DiscoveredLegacyConfigSource],
    sources: &[LoadedLegacyConfigSource],
) -> ConfigMigrationTransformResult {
    let configs = loaded_configs(discovered, sources);
    let not_imported = not_imported_diagnostics(configs.iter().filter(|config| {
        config.metadata.kind == LegacyConfigSourceKind::UserConfig
            || config.metadata.kind == LegacyConfigSourceKind::ProfileConfig
    }));
    let root_configs: Vec<&LoadedConfig<'_>> = configs
        .iter()
        .filter(|config| config.metadata.kind == LegacyConfigSourceKind::UserConfig)
        .collect();
    let roots = unique(
        root_configs
            .iter()
            .filter_map(|config| config.metadata.base_root.as_deref()),
    );
    let root_by_directory: Vec<(&str, Map<String, Value>)> = roots
        .into_iter()
        .map(|root| {
            let members: Vec<&LoadedConfig<'_>> = root_configs
                .iter()
                .copied()
                .filter(|config| config.metadata.base_root.as_deref() == Some(root))
                .collect();
            (root, merged_configs(&members))
        })
        .collect();
    let empty = Map::new();
    let mut profiles = Map::new();
    for profile in unique(
        configs
            .iter()
            .filter_map(|config| config.metadata.profile.as_deref()),
    ) {
        let differences: Vec<LoadedConfig<'_>> = configs
            .iter()
            .filter(|config| {
                config.metadata.kind == LegacyConfigSourceKind::ProfileConfig
                    && config.metadata.profile.as_deref() == Some(profile)
            })
            .map(|config| {
                let root = config.metadata.base_root.as_deref().unwrap_or_default();
                let base = root_by_directory
                    .iter()
                    .find(|(directory, _)| *directory == root)
                    .map_or(&empty, |(_, merged)| merged);
                LoadedConfig {
                    metadata: config.metadata,
                    value: deep_difference(base, &config.value),
                    not_imported: config.not_imported.clone(),
                }
            })
            .collect();
        let difference = merged_configs(&differences.iter().collect::<Vec<_>>());
        if !difference.is_empty() {
            let mut entry = Map::new();
            entry.insert("[opencode]".into(), Value::Object(difference));
            profiles.insert(profile.to_string(), Value::Object(entry));
        }
    }
    let user_discovered: Vec<DiscoveredLegacyConfigSource> = discovered
        .iter()
        .filter(|source| source.project_root.is_none())
        .cloned()
        .collect();
    document_with_history(
        merged_configs(&root_configs),
        profiles,
        &user_discovered,
        sources,
        not_imported,
    )
}

fn transform_project_sources(
    input: &TransformOpenCodeSourcesInput<'_>,
    project_root: &str,
) -> ConfigMigrationTransformResult {
    let discovered: Vec<DiscoveredLegacyConfigSource> = input
        .discovered
        .iter()
        .filter(|source| source.project_root.as_deref() == Some(project_root))
        .cloned()
        .collect();
    let configs = loaded_configs(&discovered, input.sources);
    let not_imported = not_imported_diagnostics(configs.iter());
    let merged = merged_configs(&configs.iter().collect::<Vec<_>>());
    document_with_history(merged, Map::new(), &discovered, input.sources, not_imported)
}

pub fn transform_open_code_sources(
    input: &TransformOpenCodeSourcesInput<'_>,
) -> ConfigMigrationTransformResult {
    match input.scope {
        OpenCodeTransformScope::User => transform_user_sources(input.discovered, input.sources),
        OpenCodeTransformScope::Project { project_root } => {
            transform_project_sources(input, project_root)
        }
    }
}
