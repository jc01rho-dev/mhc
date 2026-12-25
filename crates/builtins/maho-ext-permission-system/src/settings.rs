use crate::{
    cli::parse_permission_preset_name,
    config::{DEFAULT_PERMISSION_PRESET, expand, from_config, preset_within, rules_for_preset},
    evaluate::evaluate,
    storage::load_approved,
    types::{Action, PermissionPresetLayer, PermissionPresetName, PermissionValue, Rule, Ruleset},
};
use maho_core::settings_manager::SettingsManager;
use serde_json::{Map, Value};
use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("{0}")]
    InvalidPreset(String),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
fn scope_preset(
    settings: &Map<String, Value>,
    scope: &str,
) -> Result<Option<PermissionPresetName>, SettingsError> {
    let Some(value) = settings.get("permissionPreset") else {
        return Ok(None);
    };
    let Some(name) = value.as_str() else {
        return Err(SettingsError::InvalidPreset(format!(
            "Invalid {scope} permissionPreset {value}. Expected a string."
        )));
    };
    parse_permission_preset_name(name).map(Some).ok_or_else(||SettingsError::InvalidPreset(format!("Invalid {scope} permissionPreset \"{name}\". Expected one of: guarded, full-access, workspace, accept-edits, auto, read-only, ask.")))
}
/// The actions a settings entry may name, exactly; anything else (`"Allow"`, `true`, `"allow "`) is not an action
/// and fails closed to `ask`, with a notice naming it (senpi#8338).
const ACTIONS: [&str; 3] = ["allow", "ask", "deny"];

/// One action of a settings `permission` map, as read: the action to keep, and the original value when it was not a
/// known action (so the caller can name it in the notice).
fn known_action(value: &Value) -> (Value, Option<Value>) {
    match value.as_str() {
        Some(action) if ACTIONS.contains(&action) => (value.clone(), None),
        _ => (Value::from("ask"), Some(value.clone())),
    }
}

fn scope_config_rules(
    settings: &Map<String, Value>,
    home: &str,
    layer: &str,
    unknown_actions: &mut Vec<String>,
) -> Result<Ruleset, SettingsError> {
    let Some(config) = settings.get("permission").and_then(Value::as_object) else {
        return Ok(Vec::new());
    };
    let mut noted = Vec::new();
    let mut entry = |permission: &str, pattern: &str, value: &Value| {
        // A `null` is malformed, not an action, wherever it sits: it still fails the parse, as it always did.
        if value.is_null() {
            return value.clone();
        }
        let (action, unknown) = known_action(value);
        if let Some(unknown) = unknown {
            noted.push(format!(
                "{layer} {permission}: {} = {unknown}",
                serde_json::to_string(pattern).unwrap_or_else(|_| pattern.into())
            ));
        }
        action
    };
    let config = config
        .iter()
        .map(|(permission, value)| {
            let value = match value {
                Value::Object(patterns) => Value::Object(
                    patterns
                        .iter()
                        .map(|(pattern, action)| {
                            (pattern.clone(), entry(permission, pattern, action))
                        })
                        .collect(),
                ),
                value => entry(permission, "*", value),
            };
            Ok((
                permission.clone(),
                serde_json::from_value::<PermissionValue>(value)?,
            ))
        })
        .collect::<Result<Vec<_>, serde_json::Error>>()?;
    unknown_actions.append(&mut noted);
    Ok(from_config(&config, home)?)
}
fn preset_name(preset: PermissionPresetName) -> &'static str {
    match preset {
        PermissionPresetName::Guarded => "guarded",
        PermissionPresetName::FullAccess => "full-access",
        PermissionPresetName::Workspace => "workspace",
        PermissionPresetName::AcceptEdits => "accept-edits",
        PermissionPresetName::Auto => "auto",
        PermissionPresetName::ReadOnly => "read-only",
        PermissionPresetName::Ask => "ask",
    }
}
/// The project preset as honoured (senpi#8324): an untrusted project may only narrow the person's own preset (global,
/// else the default). A wider or incomparable one is ignored, with its rules, and the notice names it.
fn honoured_project_preset(
    project_trusted: bool,
    project_preset: Option<PermissionPresetName>,
    global_preset: Option<PermissionPresetName>,
) -> (Option<PermissionPresetName>, Option<String>) {
    let own_preset = global_preset.unwrap_or(DEFAULT_PERMISSION_PRESET);
    match project_preset {
        Some(preset) if !project_trusted && !preset_within(preset, own_preset) => (
            None,
            Some(format!(
                "Project permission preset \"{}\" ignored: the project is not trusted, and that preset allows more than your preset \"{}\".",
                preset_name(preset),
                preset_name(own_preset)
            )),
        ),
        _ => (project_preset, None),
    }
}
/// The project `permission` rules as honoured (senpi#8333): an untrusted project may only narrow, so its `allow`
/// rules are ignored and the notice names them, and its `ask` and `deny` rules are narrow-only: they apply only
/// where they are stricter than the person's own layers (an `ask` never loosens a user's `deny`).
fn honoured_project_rules(project_trusted: bool, rules: Ruleset) -> (Ruleset, Option<String>) {
    if project_trusted {
        return (rules, None);
    }
    let (mut narrowing, ignored): (Ruleset, Ruleset) = rules
        .into_iter()
        .partition(|rule| rule.action != Action::Allow);
    for rule in &mut narrowing {
        rule.narrow_only = true;
    }
    if ignored.is_empty() {
        return (narrowing, None);
    }
    let names = ignored
        .iter()
        .map(|rule| {
            format!(
                "{}: {}",
                rule.permission,
                serde_json::to_string(&rule.pattern).unwrap_or_else(|_| rule.pattern.clone())
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    (
        narrowing,
        Some(format!(
            "Project permission rules ignored: the project is not trusted, so its allow rules ({names}) cannot run anything without a prompt."
        )),
    )
}
/// A project scope's parsed setting under the session's trust decision (senpi#8324): an untrusted project's file is
/// read so its deny rules can narrow, so a value in it that does not parse is ignored and named in the notice rather
/// than failing the session; a trusted project's still fails resolution.
fn honoured_project_parse<T: Default>(
    project_trusted: bool,
    parsed: Result<T, SettingsError>,
) -> Result<(T, Option<String>), SettingsError> {
    match parsed {
        Ok(value) => Ok((value, None)),
        Err(error) if !project_trusted => Ok((
            T::default(),
            Some(format!(
                "Project permission setting ignored because the project is not trusted: {error}"
            )),
        )),
        Err(error) => Err(error),
    }
}
/// The session's effective permission configuration: the merged rules (default preset, global, project,
/// CLI preset, CLI rules, in that order) and the preset that is in force (CLI, else project, else global, else default).
#[derive(Clone, Debug)]
pub struct ResolvedPermissionConfig {
    pub rules: Ruleset,
    pub preset: PermissionPresetName,
    /// The settings layer the preset came from; a project's own full-access never collapses user asks (senpi#6918).
    pub preset_layer: PermissionPresetLayer,
    /// The ignored untrusted project preset (senpi#8324), shown as a warning when a context attaches.
    pub notice: Option<String>,
}
/// The session's effective approval behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalSummary {
    Never,
    OnRequest,
    Untrusted,
}
impl ApprovalSummary {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::OnRequest => "on-request",
            Self::Untrusted => "untrusted",
        }
    }
}
/// The settings files this manager could not load, one refusal line per file (senpi#2624, senpi#6556).
///
/// A file that fails to parse reads as empty settings, so every permission rule it declares - deny rules
/// included - would silently stop applying while the session looked normal. The fork keeps load errors on
/// the manager instead of throwing, so callers that admit tool calls turn a non-empty result into a refusal.
pub fn permission_settings_load_failures(manager: &SettingsManager) -> Vec<String> {
    manager
        .errors()
        .iter()
        .filter(|entry| entry.is_load_failure())
        .map(describe_load_failure)
        .collect()
}

fn describe_load_failure(entry: &maho_core::settings_manager::SettingsError) -> String {
    let scope = match entry.scope {
        maho_core::settings_manager::SettingsScope::Global => "global",
        maho_core::settings_manager::SettingsScope::Project => "project",
    };
    // `path:line:column` for a syntax error, as senpi's guard names it.
    let location = entry.path.as_deref().map_or_else(
        || format!("the {scope} settings"),
        |path| match entry.position() {
            Some((line, column)) => format!("{path}:{line}:{column}"),
            None => path.to_owned(),
        },
    );
    format!(
        "Failed to load {scope} settings at {location}: {}. Its permission rules (deny rules included) cannot be applied, so every tool call is refused. Fix the file at that location (or move it aside), then run /reload or restart maho.",
        entry.message()
    )
}

/// [`resolve_permission_config_for`] with the trust decision `manager` holds.
pub fn resolve_permission_config(
    manager: &SettingsManager,
    cli: &[crate::types::Rule],
    home: &str,
    preset: Option<PermissionPresetName>,
) -> Result<ResolvedPermissionConfig, SettingsError> {
    resolve_permission_config_for(manager, cli, home, preset, manager.is_project_trusted())
}
/// The effective configuration under the session's trust decision for the project (senpi#8324): an untrusted
/// project's `permissionPreset` may narrow the person's preset but never widen it.
pub fn resolve_permission_config_for(
    manager: &SettingsManager,
    cli: &[crate::types::Rule],
    home: &str,
    preset: Option<PermissionPresetName>,
    project_trusted: bool,
) -> Result<ResolvedPermissionConfig, SettingsError> {
    let mut unknown_actions = Vec::new();
    let global_preset = scope_preset(manager.get_global(), "global")?;
    let global_rules =
        scope_config_rules(manager.get_global(), home, "global", &mut unknown_actions)?;
    let (parsed_preset, preset_parse_notice) = honoured_project_parse(
        project_trusted,
        scope_preset(manager.get_project(), "project"),
    )?;
    let (project_preset, preset_notice) =
        honoured_project_preset(project_trusted, parsed_preset, global_preset);
    let (parsed_rules, rules_parse_notice) = honoured_project_parse(
        project_trusted,
        scope_config_rules(manager.get_project(), home, "project", &mut unknown_actions),
    )?;
    let (project_rules, rules_notice) = honoured_project_rules(project_trusted, parsed_rules);
    let unknown_notice = (!unknown_actions.is_empty()).then(|| {
        format!(
            "Permission rules with an unknown action were treated as \"ask\" (expected allow, ask or deny): {}.",
            unknown_actions.join(", ")
        )
    });
    let notices = [
        preset_parse_notice,
        preset_notice,
        rules_parse_notice,
        rules_notice,
        unknown_notice,
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    let notice = (!notices.is_empty()).then(|| notices.join(" "));
    let mut rules = rules_for_preset(DEFAULT_PERMISSION_PRESET);
    if let Some(global_preset) = global_preset {
        rules.extend(rules_for_preset(global_preset));
    }
    // An untrusted project's preset is the person's own preset narrowed, so it sits beneath the person's rules:
    // appended after them it would override a global deny or ask rule of theirs and widen it.
    if !project_trusted && let Some(project_preset) = project_preset {
        rules.extend(rules_for_preset(project_preset));
    }
    rules.extend(global_rules);
    if project_trusted && let Some(project_preset) = project_preset {
        rules.extend(rules_for_preset(project_preset));
    }
    rules.extend(project_rules);
    if let Some(preset) = preset {
        rules.extend(rules_for_preset(preset));
    }
    // A `--permission` rule names the home directory like a settings rule does.
    rules.extend(cli.iter().map(|rule| Rule {
        pattern: expand(&rule.pattern, home),
        ..rule.clone()
    }));
    // The honoured project preset, never the raw file value: an ignored untrusted preset names no layer.
    let (effective, preset_layer) = if let Some(preset) = preset {
        (preset, PermissionPresetLayer::Cli)
    } else if let Some(preset) = project_preset {
        (preset, PermissionPresetLayer::Project)
    } else if let Some(preset) = global_preset {
        (preset, PermissionPresetLayer::Global)
    } else {
        (DEFAULT_PERMISSION_PRESET, PermissionPresetLayer::Default)
    };
    Ok(ResolvedPermissionConfig {
        rules,
        preset: effective,
        preset_layer,
        notice,
    })
}
/// `untrusted` for the read-only and ask presets. Otherwise the rules are evaluated last-match-wins (as the runtime
/// does, so the always-prepended default base is overridden by later presets) for representative permissions:
/// any `ask` -> `on-request`, none -> `never`.
pub fn effective_approval_summary(config: &ResolvedPermissionConfig) -> ApprovalSummary {
    if matches!(
        config.preset,
        PermissionPresetName::ReadOnly | PermissionPresetName::Ask
    ) {
        return ApprovalSummary::Untrusted;
    }
    let asks = [
        "bash",
        "edit",
        "read",
        "external_directory",
        "credential_file",
    ]
    .iter()
    .any(|permission| evaluate(permission, "/probe/path", &[&config.rules]).action == Action::Ask);
    if asks {
        ApprovalSummary::OnRequest
    } else {
        ApprovalSummary::Never
    }
}
pub fn load_permission_settings(
    manager: &SettingsManager,
    cli: &[crate::types::Rule],
    agent_dir: &Path,
    project: (&Path, &str),
    preset: Option<PermissionPresetName>,
) -> Result<(Ruleset, Ruleset), SettingsError> {
    let (resolved, approved) = load_permission_settings_for(
        manager,
        cli,
        agent_dir,
        project,
        preset,
        manager.is_project_trusted(),
    )?;
    Ok((resolved.rules, approved))
}
/// The resolved configuration (rules, preset in force, ignored-preset notice) and the approved rules, under the
/// session's trust decision for the project (senpi#8324).
pub fn load_permission_settings_for(
    manager: &SettingsManager,
    cli: &[crate::types::Rule],
    agent_dir: &Path,
    project: (&Path, &str),
    preset: Option<PermissionPresetName>,
    project_trusted: bool,
) -> Result<(ResolvedPermissionConfig, Ruleset), SettingsError> {
    let resolved = resolve_permission_config_for(manager, cli, project.1, preset, project_trusted)?;
    Ok((resolved, load_approved(agent_dir, project.0)))
}

/// The preset a session runs under when it is not the default: `--permission-preset`, else project, else global `permissionPreset`.
/// `None` means the default (full-access) applies, so children must not be handed a preset.
/// `project_trusted` is the session's own trust decision, as in [`resolve_permission_config_for`].
pub fn explicit_non_default_preset(
    manager: &SettingsManager,
    cli: Option<PermissionPresetName>,
    project_trusted: bool,
) -> Option<PermissionPresetName> {
    let from = |settings: &Map<String, Value>| {
        settings
            .get("permissionPreset")
            .and_then(Value::as_str)
            .and_then(parse_permission_preset_name)
    };
    let global = from(manager.get_global());
    // senpi#8324: an untrusted project's preset that would widen the person's is not the one in force.
    let (project, _) =
        honoured_project_preset(project_trusted, from(manager.get_project()), global);
    cli.or(project)
        .or(global)
        .filter(|preset| *preset != DEFAULT_PERMISSION_PRESET)
}
