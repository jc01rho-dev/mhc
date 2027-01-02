use maho_core::credential_pool::selection_order::{AccountStrategy, parse_account_strategy};
use serde_json::{Map, Value};
use sha2::Digest;
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
#[derive(Clone, Debug, Default)]
pub struct ProviderSettings {
    pub values: Map<String, Value>,
    pub prompt_mode_from_env: bool,
    /// senpi `resumeModeSource`: the layer that set `resumeMode`; `None` for settings built outside [`load`].
    pub resume_mode_source: Option<&'static str>,
}
fn valid_choice(key: &str, value: &Value) -> bool {
    let choices: &[&str] = match key {
        "systemPromptMode" => &["preset-append", "full", "override"],
        "resumeMode" => &["auto", "off"],
        "tokenInjection" => &["oauth-slots", "config-dir", "ambient"],
        "compactionOwner" => &["senpi", "sdk"],
        "coldSeedReplay" => &["frames", "flat"],
        _ => return false,
    };
    value.as_str().is_some_and(|s| choices.contains(&s))
}
fn parse(value: &Value) -> Map<String, Value> {
    let mut result = Map::new();
    let Some(object) = value.as_object() else {
        return result;
    };
    for (key, value) in object {
        let valid = match key.as_str() {
            "enabled"
            | "appendSystemPrompt"
            | "strictMcpConfig"
            | "accountFallback"
            | "claudeAiConnectors"
            | "weeklyResetTieBreak" => value.is_boolean(),
            "systemPromptFile" | "pinnedAccount" => value.as_str().is_some_and(|s| !s.is_empty()),
            // senpi row 161: `contextFiles.agentDirOnly` gates the user setting source and the home
            // AGENTS.md in this extension's turns, so the parsed provider settings must carry it.
            "contextFiles" => value.as_object().is_some_and(|object| {
                object.get("agentDirOnly").is_some_and(Value::is_boolean)
                    || object.get("stopAt").is_some_and(Value::is_string)
            }),
            "settingSources" => value.as_array().is_some_and(|items| {
                items.iter().all(|v| {
                    v.as_str()
                        .is_some_and(|s| ["user", "project", "local"].contains(&s))
                })
            }),
            "compactionOwner" => value
                .as_str()
                .is_some_and(|s| ["senpi", "sdk"].contains(&s)),
            // Kept as written: [`account_strategy`] reports an invalid value instead of ignoring it (omo#10146).
            "accountStrategy" => true,
            "coldSeedReplay" => value
                .as_str()
                .is_some_and(|s| ["frames", "flat"].contains(&s)),
            _ => valid_choice(key, value),
        };
        if valid {
            result.insert(key.clone(), value.clone());
        }
    }
    result
}
/// Prefix of every environment variable [`load`] reads.
pub const ENVIRONMENT_PREFIX: &str = "SENPI_CLAUDE_SDK_OAUTH_";

pub fn load(
    global: &Value,
    project: &Value,
    environment: &BTreeMap<String, String>,
) -> ProviderSettings {
    let block = |settings: &Value| {
        settings
            .get("anthropicSubscriptionProvider")
            .filter(|v| !v.is_null())
            .or_else(|| settings.get("claudeSdkOauthProvider"))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let global_values = parse(&block(global));
    let project_values = parse(&block(project));
    // Row 161 (senpi#7561): `contextFiles.agentDirOnly` is a top-level settings key, not a provider
    // block key - the merged settings the extension decides on carry it next to the provider values
    // (`contextFiles` at the top of settings.json). Carry the top-level value into `values` (project
    // layer wins) so `setting_sources`/`build_query_configuration` see the launch's flag.
    let top_context_files = |settings: &Value| {
        settings
            .get("contextFiles")
            .filter(|v| {
                v.get("agentDirOnly").is_some_and(|a| a.is_boolean())
                    || v.get("stopAt").is_some_and(Value::is_string)
            })
            .cloned()
    };
    // senpi `parseProviderSettings` rejects an invalid strategy in either layer, so a valid project value never hides
    // an invalid global one.
    let invalid_strategy = [&global_values, &project_values]
        .into_iter()
        .find_map(|layer| {
            layer.get("accountStrategy").filter(|value| {
                parse_account_strategy(Some(*value), ACCOUNT_STRATEGY_FIELD).is_err()
            })
        })
        .cloned();
    let mut values = global_values;
    values.extend(project_values);
    if let Some(cf) = top_context_files(global) {
        values.insert("contextFiles".into(), cf);
    }
    if let Some(cf) = top_context_files(project) {
        values.insert("contextFiles".into(), cf);
    }
    // senpi `resolveInstructionScope`: the brand's CONTEXT_FILES_AGENT_DIR_ONLY / CONTEXT_FILES_STOP_AT
    // value wins over the setting (an unrecognised flag or an empty stopAt falls back to it).
    let env_map: std::collections::HashMap<String, String> = environment
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let env_flag =
        maho_core::brand::env_value("CONTEXT_FILES_AGENT_DIR_ONLY", &env_map).and_then(|value| {
            match value.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => Some(true),
                "0" | "false" | "no" | "off" => Some(false),
                _ => None,
            }
        });
    let env_stop_at = maho_core::brand::env_value("CONTEXT_FILES_STOP_AT", &env_map)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    if env_flag.is_some() || env_stop_at.is_some() {
        if !values.contains_key("contextFiles") {
            values.insert("contextFiles".into(), Value::Object(Map::new()));
        }
        if let Some(object) = values
            .get_mut("contextFiles")
            .and_then(Value::as_object_mut)
        {
            if let Some(flag) = env_flag {
                object.insert("agentDirOnly".into(), Value::Bool(flag));
            }
            if let Some(stop_at) = env_stop_at {
                object.insert("stopAt".into(), Value::String(stop_at));
            }
        }
    }
    if let Some(invalid) = &invalid_strategy {
        values.insert("accountStrategy".into(), invalid.clone());
    }
    let mut env = Map::new();
    for (suffix, key) in [
        ("SYSTEM_PROMPT_MODE", "systemPromptMode"),
        ("SYSTEM_PROMPT_FILE", "systemPromptFile"),
        ("RESUME", "resumeMode"),
        ("TOKEN_INJECTION", "tokenInjection"),
        ("PINNED_ACCOUNT", "pinnedAccount"),
        ("COMPACTION_OWNER", "compactionOwner"),
        ("REPLAY", "coldSeedReplay"),
    ] {
        if let Some(value) = environment.get(&format!("{ENVIRONMENT_PREFIX}{suffix}")) {
            env.insert(key.into(), Value::String(value.clone()));
        }
    }
    for (name, key) in [
        ("SENPI_CLAUDE_SDK_OAUTH_ENABLED", "enabled"),
        ("SENPI_CLAUDE_SDK_OAUTH_ACCOUNT_FALLBACK", "accountFallback"),
        (
            "SENPI_CLAUDE_SDK_OAUTH_CLAUDEAI_CONNECTORS",
            "claudeAiConnectors",
        ),
    ] {
        if let Some(value) = environment.get(name) {
            match value.to_lowercase().as_str() {
                "true" | "1" => {
                    env.insert(key.into(), Value::Bool(true));
                }
                "false" | "0" => {
                    env.insert(key.into(), Value::Bool(false));
                }
                _ => {}
            }
        }
    }
    if let Some(value) = environment.get("SENPI_CLAUDE_SDK_OAUTH_SETTING_SOURCES") {
        env.insert(
            "settingSources".into(),
            Value::Array(if value.is_empty() {
                Vec::new()
            } else {
                value
                    .split(',')
                    .map(|s| Value::String(s.trim().into()))
                    .collect()
            }),
        );
    }
    let env = parse(&Value::Object(env));
    let prompt_mode_from_env = env.contains_key("systemPromptMode");
    values.extend(env);
    // The env layer has no `accountStrategy`, so an invalid file value cannot be hidden by it.
    if let Some(invalid) = invalid_strategy {
        values.insert("accountStrategy".into(), invalid);
    }
    let resume_mode_source = values
        .contains_key("resumeMode")
        .then(|| resume_mode_source(project, environment));
    ProviderSettings {
        values,
        prompt_mode_from_env,
        resume_mode_source,
    }
}
#[derive(Debug, PartialEq, Eq)]
pub struct ResolvedPromptMode {
    pub mode: String,
    pub source: &'static str,
    pub conflict: bool,
}
pub fn resolve_prompt_mode(settings: &ProviderSettings) -> ResolvedPromptMode {
    if let Some(mode) = settings
        .values
        .get("systemPromptMode")
        .and_then(Value::as_str)
    {
        return ResolvedPromptMode {
            mode: mode.into(),
            source: if settings.prompt_mode_from_env {
                "env"
            } else {
                "setting"
            },
            conflict: settings.values.contains_key("appendSystemPrompt"),
        };
    }
    if let Some(append) = settings
        .values
        .get("appendSystemPrompt")
        .and_then(Value::as_bool)
    {
        return ResolvedPromptMode {
            mode: if append { "full" } else { "preset-append" }.into(),
            source: "legacy",
            conflict: false,
        };
    }
    ResolvedPromptMode {
        mode: "full".into(),
        source: "default",
        conflict: false,
    }
}
/// `contextFiles.agentDirOnly` (senpi `InstructionScope`): no instruction from the user's home
/// reaches the turn.
pub fn agent_dir_only(settings: &ProviderSettings) -> bool {
    settings
        .values
        .get("contextFiles")
        .and_then(|value| value.get("agentDirOnly"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// senpi `resolveInstructionScope` / `loadInstructionScopeFromDisk`: the upward-walk boundary for a
/// session in `agent_dir`, resolved against the user's home directory.
pub fn instruction_scope(
    settings: &ProviderSettings,
    agent_dir: &std::path::Path,
) -> crate::prompt_append::InstructionScope {
    instruction_scope_with_home(settings, agent_dir, &maho_core::config::home_dir())
}

/// The same scope against an injected home, so a fixture can name a temporary home.
pub fn instruction_scope_with_home(
    settings: &ProviderSettings,
    agent_dir: &std::path::Path,
    home: &str,
) -> crate::prompt_append::InstructionScope {
    let context_files = settings.values.get("contextFiles");
    let agent_dir_only = context_files
        .and_then(|value| value.get("agentDirOnly"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let stop_at = context_files
        .and_then(|value| value.get("stopAt"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let limits = maho_core::context_files::ContextFileLimits {
        agent_dir_only,
        stop_at,
        ..Default::default()
    };
    crate::prompt_append::InstructionScope {
        agent_dir_only,
        stop_at_key: limits.stop_at_key(&agent_dir.to_string_lossy(), home),
        home: home.to_owned(),
    }
}

/// `resumeModeSource`: which layer set `resumeMode` (environment, project, else global), so a
/// `disabled`/`resume_mode_off` notice can name it.
pub fn resume_mode_source(project: &Value, environment: &BTreeMap<String, String>) -> &'static str {
    let block = |settings: &Value| {
        settings
            .get("anthropicSubscriptionProvider")
            .filter(|v| !v.is_null())
            .or_else(|| settings.get("claudeSdkOauthProvider"))
            .cloned()
            .unwrap_or(Value::Null)
    };
    if environment
        .get("SENPI_CLAUDE_SDK_OAUTH_RESUME")
        .is_some_and(|value| valid_choice("resumeMode", &Value::String(value.clone())))
    {
        return "env";
    }
    if parse(&block(project)).contains_key("resumeMode") {
        return "project";
    }
    "global"
}
/// `accountFallback` (senpi#3465): whether another managed account may serve after a failure. Defaults to true.
pub fn account_fallback(settings: &ProviderSettings) -> bool {
    settings
        .values
        .get("accountFallback")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}
/// `weeklyResetTieBreak` (senpi#6824): break new-session weekly-usage ties toward capacity that resets within
/// 24 hours. Defaults to false.
pub fn weekly_reset_tie_break(settings: &ProviderSettings) -> bool {
    settings
        .values
        .get("weeklyResetTieBreak")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}
const ACCOUNT_STRATEGY_FIELD: &str = "anthropicSubscriptionProvider.accountStrategy";
/// `accountStrategy` (omo#10146): how a new session picks its account; absent means cache-affine. A value other than
/// the three strategy names, in either settings layer, is an error naming the field.
pub fn account_strategy(settings: &ProviderSettings) -> anyhow::Result<Option<AccountStrategy>> {
    parse_account_strategy(
        settings.values.get("accountStrategy"),
        ACCOUNT_STRATEGY_FIELD,
    )
    .map_err(anyhow::Error::msg)
}
/// How a cold seed re-sends the history: `frames` seeds it as native turns of a resumed Claude Code transcript
/// (senpi#1977); `flat` sends the legacy single `<conversation_history>` user message.
pub fn resolve_cold_seed_replay(settings: &ProviderSettings) -> &'static str {
    match settings
        .values
        .get("coldSeedReplay")
        .and_then(Value::as_str)
    {
        Some("flat") => "flat",
        _ => "frames",
    }
}

/// `claudeAiConnectors`: account-level `claude.ai` MCP connectors stay off unless explicitly opted in.
pub fn resolve_claude_ai_connectors_enabled(settings: &ProviderSettings) -> bool {
    settings
        .values
        .get("claudeAiConnectors")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}
pub fn resolve_compaction_owner(settings: &ProviderSettings) -> &str {
    settings
        .values
        .get("compactionOwner")
        .and_then(Value::as_str)
        .unwrap_or("senpi")
}
struct DiskCache {
    key: String,
    global: Value,
    project: Value,
}
fn disk_cache() -> &'static Mutex<Option<DiskCache>> {
    static CACHE: OnceLock<Mutex<Option<DiskCache>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}
/// senpi `loadAnthropicSubscriptionProviderSettingsFromDisk(sessionCwd, projectTrusted)`: the settings belong to
/// the session cwd; a missing or relative one is refused, never replaced by the host working directory. Project
/// settings count only when `project_trusted` (the caller's decided trust); a caller with no trust source passes
/// false.
pub fn load_from_disk(
    cwd: &std::path::Path,
    agent_dir: &std::path::Path,
    home_dir: &std::path::Path,
    environment: &BTreeMap<String, String>,
    project_trusted: bool,
) -> anyhow::Result<ProviderSettings> {
    let cwd = crate::session_cwd::require_anthropic_subscription_cwd(Some(cwd))?;
    let global_path = maho_core::settings_manager::get_settings_path(
        &cwd.to_string_lossy(),
        &agent_dir.to_string_lossy(),
        maho_core::settings_manager::SettingsScope::Global,
        &home_dir.to_string_lossy(),
    );
    let project_path = maho_core::settings_manager::get_settings_path(
        &cwd.to_string_lossy(),
        &agent_dir.to_string_lossy(),
        maho_core::settings_manager::SettingsScope::Project,
        &home_dir.to_string_lossy(),
    );
    let revision = |path: &str| {
        std::fs::read(path)
            .map(|bytes| format!("{:x}", sha2::Sha256::digest(bytes)))
            .unwrap_or_else(|_| "missing".into())
    };
    // The trust is part of the cache key (senpi `settingsManagerFor`): an untrusted load must never serve the
    // project settings a trusted load cached, nor the other way round.
    let key = format!(
        "{project_trusted}|{}|{}|{}|{}|{}",
        cwd.display(),
        global_path,
        revision(&global_path),
        project_path,
        // An untrusted load never reads the project's settings, not even to fingerprint them.
        if project_trusted {
            revision(&project_path)
        } else {
            "untrusted".to_owned()
        }
    );
    let mut cache = disk_cache().lock().expect("settings disk cache");
    if cache.as_ref().is_none_or(|cached| cached.key != key) {
        let load = |path: &str| {
            std::fs::read_to_string(path)
                .ok()
                .and_then(|text| maho_core::settings_manager::parse_settings_json(&text).ok())
                .map(Value::Object)
                .unwrap_or(Value::Null)
        };
        *cache = Some(DiskCache {
            key,
            global: load(&global_path),
            // senpi `settingsManagerFor(sessionCwd, projectTrusted)`: an untrusted caller never reads the
            // project's settings file, whatever it holds.
            project: if project_trusted {
                load(&project_path)
            } else {
                Value::Null
            },
        });
    }
    let cached = cache.as_ref().expect("settings cache populated");
    Ok(load(&cached.global, &cached.project, environment))
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn settings_precedence_and_invalid_values() {
        let global = json!({"claudeSdkOauthProvider":{"enabled":true,"resumeMode":"auto","pinnedAccount":"global"}});
        let project = json!({"anthropicSubscriptionProvider":{"enabled":false,"resumeMode":"bad","pinnedAccount":"project","settingSources":["user"]}});
        let environment = [
            ("SENPI_CLAUDE_SDK_OAUTH_ENABLED".into(), "TRUE".into()),
            ("SENPI_CLAUDE_SDK_OAUTH_SETTING_SOURCES".into(), "".into()),
        ]
        .into();
        let settings = load(&global, &project, &environment);
        assert_eq!(settings.values["enabled"], true);
        assert_eq!(settings.values["resumeMode"], "auto");
        assert_eq!(settings.values["pinnedAccount"], "project");
        assert_eq!(settings.values["settingSources"], json!([]));
    }
    #[test]
    fn prompt_modes_preserve_source_and_legacy_conflict() {
        let settings = load(&json!({}), &json!({}), &BTreeMap::new());
        assert_eq!(resolve_prompt_mode(&settings).source, "default");
        let project = json!({"anthropicSubscriptionProvider":{"appendSystemPrompt":false}});
        let settings = load(&json!({}), &project, &BTreeMap::new());
        assert_eq!(resolve_prompt_mode(&settings).mode, "preset-append");
        let environment = [(
            "SENPI_CLAUDE_SDK_OAUTH_SYSTEM_PROMPT_MODE".into(),
            "override".into(),
        )]
        .into();
        let settings = load(&json!({}), &project, &environment);
        assert_eq!(
            resolve_prompt_mode(&settings),
            ResolvedPromptMode {
                mode: "override".into(),
                source: "env",
                conflict: true
            }
        );
    }
    #[test]
    fn compaction_owner_defaults_and_obeys_setting_precedence() {
        let settings = load(&json!({}), &json!({}), &BTreeMap::new());
        assert_eq!(resolve_compaction_owner(&settings), "senpi");
        let settings = load(
            &json!({"anthropicSubscriptionProvider":{"compactionOwner":"sdk"}}),
            &json!({"anthropicSubscriptionProvider":{"compactionOwner":"senpi"}}),
            &BTreeMap::new(),
        );
        assert_eq!(resolve_compaction_owner(&settings), "senpi");
    }
    #[test]
    fn claude_ai_connectors_default_off_and_obey_env_over_project_over_global() {
        let global = json!({"anthropicSubscriptionProvider":{"claudeAiConnectors":true}});
        let project = json!({"anthropicSubscriptionProvider":{"claudeAiConnectors":false}});
        assert!(!resolve_claude_ai_connectors_enabled(&load(
            &json!({}),
            &json!({}),
            &BTreeMap::new()
        )));
        assert!(!resolve_claude_ai_connectors_enabled(&load(
            &global,
            &project,
            &BTreeMap::new()
        )));
        assert!(resolve_claude_ai_connectors_enabled(&load(
            &global,
            &json!({}),
            &BTreeMap::new()
        )));
        let environment: BTreeMap<String, String> = [(
            "SENPI_CLAUDE_SDK_OAUTH_CLAUDEAI_CONNECTORS".into(),
            "true".into(),
        )]
        .into();
        assert!(resolve_claude_ai_connectors_enabled(&load(
            &json!({}),
            &project,
            &environment
        )));
        // An invalid value is ignored, so the project layer still wins.
        let invalid: BTreeMap<String, String> = [(
            "SENPI_CLAUDE_SDK_OAUTH_CLAUDEAI_CONNECTORS".into(),
            "bad".into(),
        )]
        .into();
        assert!(!resolve_claude_ai_connectors_enabled(&load(
            &global, &project, &invalid
        )));
    }
    #[test]
    fn disk_settings_cache_reuses_revision_and_invalidates_on_content_change() {
        let directory = tempfile::tempdir().expect("directory");
        let agent = directory.path().join("agent");
        std::fs::create_dir_all(&agent).expect("agent dir");
        let project = directory.path().join(".omo");
        std::fs::create_dir_all(&project).expect("project dir");
        let settings_file = project.join("settings.json");
        std::fs::write(
            &settings_file,
            r#"{"anthropicSubscriptionProvider":{"enabled":true}}"#,
        )
        .expect("settings");
        let env = BTreeMap::new();
        assert!(
            load_from_disk(
                std::path::Path::new("relative"),
                &agent,
                directory.path(),
                &env,
                true
            )
            .is_err()
        );
        let first = load_from_disk(directory.path(), &agent, directory.path(), &env, true)
            .expect("settings");
        assert_eq!(first.values["enabled"], true);
        std::fs::write(
            &settings_file,
            r#"{"anthropicSubscriptionProvider":{"enabled":false}}"#,
        )
        .expect("update settings");
        let second = load_from_disk(directory.path(), &agent, directory.path(), &env, true)
            .expect("settings");
        assert_eq!(second.values["enabled"], false);
    }
    #[test]
    fn an_untrusted_project_settings_block_is_ignored() {
        let directory = tempfile::tempdir().expect("directory");
        let agent = directory.path().join("agent");
        std::fs::create_dir_all(&agent).expect("agent dir");
        std::fs::create_dir_all(directory.path().join(".omo")).expect("project dir");
        std::fs::write(
            directory.path().join(".omo/settings.json"),
            r#"{"anthropicSubscriptionProvider":{"tokenInjection":"ambient","enabled":false}}"#,
        )
        .expect("project settings");
        let env = BTreeMap::new();
        // senpi `loadAnthropicSubscriptionProviderSettingsFromDisk(cwd, projectTrusted)`: the project block needs trust.
        let untrusted = load_from_disk(directory.path(), &agent, directory.path(), &env, false)
            .expect("settings");
        assert!(untrusted.values.is_empty(), "{:?}", untrusted.values);
        let trusted = load_from_disk(directory.path(), &agent, directory.path(), &env, true)
            .expect("settings");
        assert_eq!(trusted.values["tokenInjection"], "ambient");
        assert_eq!(trusted.values["enabled"], false);
    }
    #[test]
    fn weekly_reset_tie_break_is_opt_in_and_obeys_project_precedence() {
        assert!(!weekly_reset_tie_break(&load(
            &json!({}),
            &json!({}),
            &BTreeMap::new()
        )));
        assert!(weekly_reset_tie_break(&load(
            &json!({"anthropicSubscriptionProvider":{"weeklyResetTieBreak":true}}),
            &json!({}),
            &BTreeMap::new()
        )));
        assert!(!weekly_reset_tie_break(&load(
            &json!({"anthropicSubscriptionProvider":{"weeklyResetTieBreak":true}}),
            &json!({"anthropicSubscriptionProvider":{"weeklyResetTieBreak":false}}),
            &BTreeMap::new()
        )));
    }

    #[test]
    fn account_fallback_and_resume_mode_source_follow_layer_precedence() {
        assert!(account_fallback(&load(
            &json!({}),
            &json!({}),
            &BTreeMap::new()
        )));
        let global =
            json!({"anthropicSubscriptionProvider":{"accountFallback":false,"resumeMode":"off"}});
        assert!(!account_fallback(&load(
            &global,
            &json!({}),
            &BTreeMap::new()
        )));
        assert!(!account_fallback(&load(
            &json!({}),
            &json!({"anthropicSubscriptionProvider":{"accountFallback":"no"}}),
            &[("SENPI_CLAUDE_SDK_OAUTH_ACCOUNT_FALLBACK".into(), "0".into())].into()
        )));
        assert!(account_fallback(&load(
            &global,
            &json!({}),
            &[(
                "SENPI_CLAUDE_SDK_OAUTH_ACCOUNT_FALLBACK".into(),
                "TRUE".into()
            )]
            .into()
        )));
        assert_eq!(resume_mode_source(&json!({}), &BTreeMap::new()), "global");
        let project = json!({"anthropicSubscriptionProvider":{"resumeMode":"off"}});
        assert_eq!(
            load(&json!({}), &project, &BTreeMap::new()).resume_mode_source,
            Some("project")
        );
        assert_eq!(
            load(&json!({}), &json!({}), &BTreeMap::new()).resume_mode_source,
            None
        );
        assert_eq!(resume_mode_source(&project, &BTreeMap::new()), "project");
        assert_eq!(
            resume_mode_source(
                &project,
                &[("SENPI_CLAUDE_SDK_OAUTH_RESUME".into(), "off".into())].into()
            ),
            "env"
        );
        assert_eq!(
            resume_mode_source(
                &project,
                &[("SENPI_CLAUDE_SDK_OAUTH_RESUME".into(), "sometimes".into())].into()
            ),
            "project"
        );
    }
    #[test]
    fn account_strategy_loads_each_name_lets_the_project_win_and_names_the_field_when_invalid() {
        // omo#10146 "account strategy settings".
        let layer =
            |strategy: Value| json!({"anthropicSubscriptionProvider":{"accountStrategy":strategy}});
        let strategy_of = |global: &Value, project: &Value| {
            account_strategy(&load(global, project, &BTreeMap::new()))
        };
        assert_eq!(strategy_of(&json!({}), &json!({})).expect("unset"), None);
        for (name, strategy) in [
            ("cache-affine", AccountStrategy::CacheAffine),
            ("fill-first", AccountStrategy::FillFirst),
            ("round-robin", AccountStrategy::RoundRobin),
        ] {
            assert_eq!(
                strategy_of(&layer(json!(name)), &json!({})).expect("valid"),
                Some(strategy)
            );
        }
        assert_eq!(
            strategy_of(&layer(json!("fill-first")), &layer(json!("round-robin"))).expect("valid"),
            Some(AccountStrategy::RoundRobin)
        );
        for invalid in [json!("random"), Value::Null, json!(7)] {
            for (global, project) in [
                (layer(invalid.clone()), json!({})),
                (layer(invalid.clone()), layer(json!("fill-first"))),
                (json!({}), layer(invalid.clone())),
            ] {
                let error = strategy_of(&global, &project).expect_err("invalid strategy");
                assert!(
                    error
                        .to_string()
                        .contains("anthropicSubscriptionProvider.accountStrategy"),
                    "{error}"
                );
            }
        }
    }
    #[test]
    fn compaction_owner_resolves_with_environment_precedence() {
        let global = json!({"anthropicSubscriptionProvider":{"compactionOwner":"senpi"}});
        let project = json!({"anthropicSubscriptionProvider":{"compactionOwner":"sdk"}});
        let settings = load(&global, &project, &BTreeMap::new());
        assert_eq!(settings.values["compactionOwner"], "sdk");
        let environment = [(
            "SENPI_CLAUDE_SDK_OAUTH_COMPACTION_OWNER".into(),
            "senpi".into(),
        )]
        .into();
        let settings = load(&global, &project, &environment);
        assert_eq!(settings.values["compactionOwner"], "senpi");
    }

    /// senpi `resolveInstructionScope` / `loadInstructionScopeFromDisk` (omo#15455): the scope comes
    /// from the user's `contextFiles` settings and the brand env vars, which win.
    #[test]
    fn instruction_scope_reads_context_files_and_env_overrides() {
        let settings = load(
            &json!({"contextFiles":{"agentDirOnly":true,"stopAt":"/boundary"}}),
            &Value::Null,
            &BTreeMap::new(),
        );
        assert!(agent_dir_only(&settings));
        let scope =
            instruction_scope_with_home(&settings, std::path::Path::new("/agent"), "/home/u");
        assert!(scope.agent_dir_only);
        assert_eq!(
            scope.stop_at_key,
            Some(maho_core::context_files::instruction_path_key("/boundary"))
        );
        assert_eq!(scope.home, "/home/u");

        let environment: BTreeMap<String, String> = [
            ("SENPI_CONTEXT_FILES_AGENT_DIR_ONLY".into(), "off".into()),
            ("SENPI_CONTEXT_FILES_STOP_AT".into(), " /env/stop ".into()),
        ]
        .into();
        let settings = load(
            &json!({"contextFiles":{"agentDirOnly":true}}),
            &Value::Null,
            &environment,
        );
        assert!(!agent_dir_only(&settings));
        let scope =
            instruction_scope_with_home(&settings, std::path::Path::new("/agent"), "/home/u");
        assert!(!scope.agent_dir_only);
        assert_eq!(
            scope.stop_at_key,
            Some(maho_core::context_files::instruction_path_key("/env/stop"))
        );
    }
}
