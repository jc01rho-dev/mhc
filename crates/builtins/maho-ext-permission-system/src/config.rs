use crate::{
    types::{Action, PermissionConfig, PermissionPresetName, PermissionValue, Rule, Ruleset},
    wildcard,
};
use std::{collections::BTreeSet, path::PathBuf};

pub const EDIT_TOOLS: [&str; 4] = ["edit", "write", "apply_patch", "multiedit"];

/// True only for a rule produced by a preset builder, never for a user's identical rule (senpi `isPresetRule`).
pub fn is_preset_rule(rule: &Rule) -> bool {
    rule.preset
}

pub const DEFAULT_PERMISSION_PRESET: PermissionPresetName = PermissionPresetName::FullAccess;
pub const ACCEPT_EDITS_PERMISSION_PRESET_CAPABILITY: &str = "permission_preset_accept_edits";
pub const AUTO_PERMISSION_PRESET_CAPABILITY: &str = "permission_preset_auto";

/// The presets each preset contains: every call the listed preset runs without a prompt, the key preset runs without one
/// too (senpi#8324). This is a partial order, not a ranking: `auto` approves allowlisted read-only shell commands that
/// `accept-edits` asks for, and asks for credential-path reads that `read-only` allows. `guarded` (fork-only) allows
/// everything `workspace` does and more, and is itself contained by `full-access`.
pub fn presets_within(bound: PermissionPresetName) -> &'static [PermissionPresetName] {
    use PermissionPresetName::{AcceptEdits, Ask, Auto, FullAccess, Guarded, ReadOnly, Workspace};
    match bound {
        FullAccess => &[
            FullAccess,
            Guarded,
            Workspace,
            AcceptEdits,
            Auto,
            ReadOnly,
            Ask,
        ],
        Guarded => &[Guarded, Workspace, AcceptEdits, Auto, ReadOnly, Ask],
        Workspace => &[Workspace, AcceptEdits, Auto, ReadOnly, Ask],
        AcceptEdits => &[AcceptEdits, ReadOnly, Ask],
        Auto => &[Auto, Ask],
        ReadOnly => &[ReadOnly, Ask],
        Ask => &[Ask],
    }
}
/// True when `preset` runs nothing without a prompt that `bound` would prompt for.
pub fn preset_within(preset: PermissionPresetName, bound: PermissionPresetName) -> bool {
    presets_within(bound).contains(&preset)
}
pub fn expand(path: &str, home: &str) -> String {
    if path == "~" {
        return home.into();
    }
    if let Some(suffix) = path
        .strip_prefix('~')
        .filter(|suffix| suffix.starts_with('/'))
    {
        return format!("{home}{suffix}");
    }
    if let Some(suffix) = path.strip_prefix("$HOME") {
        return format!("{home}{suffix}");
    }
    path.into()
}
pub fn from_config(config: &PermissionConfig, home: &str) -> Result<Ruleset, serde_json::Error> {
    let mut rules = Vec::new();
    for (permission, value) in config {
        match value {
            PermissionValue::Action(action) => rules.push(Rule {
                preset: false,
                narrow_only: false,
                permission: permission.clone(),
                pattern: "*".into(),
                action: *action,
            }),
            PermissionValue::Patterns(patterns) => {
                for (pattern, action) in patterns {
                    rules.push(Rule {
                        preset: false,
                        narrow_only: false,
                        permission: permission.clone(),
                        pattern: expand(pattern, home),
                        action: serde_json::from_value(action.clone())?,
                    });
                }
            }
        }
    }
    Ok(rules)
}
/// Locations the `guarded` preset treats as mhc-owned (and credentials as protected).
#[derive(Clone, Debug)]
pub struct PresetContext {
    pub agent_dir: PathBuf,
    pub temp_dir: PathBuf,
}
impl Default for PresetContext {
    fn default() -> Self {
        Self {
            agent_dir: PathBuf::from(maho_core::config::get_agent_dir()),
            temp_dir: std::env::temp_dir(),
        }
    }
}
pub fn rules_for_preset(preset: PermissionPresetName) -> Ruleset {
    rules_for_preset_in(preset, &PresetContext::default())
}
pub fn rules_for_preset_in(preset: PermissionPresetName, context: &PresetContext) -> Ruleset {
    rules_for_preset_built(preset, context)
}
fn rules_for_preset_built(preset: PermissionPresetName, context: &PresetContext) -> Ruleset {
    let rule = |permission: &str, action| Rule {
        preset: true,
        narrow_only: false,
        permission: permission.into(),
        pattern: "*".into(),
        action,
    };
    let credential = rule("credential_file", Action::Ask);
    match preset {
        PermissionPresetName::FullAccess => vec![rule("*", Action::Allow)],
        PermissionPresetName::Ask => vec![rule("*", Action::Ask)],
        PermissionPresetName::Auto => vec![rule("*", Action::Ask), credential],
        PermissionPresetName::Guarded => {
            let owned = |dir: String| Rule {
                preset: true,
                narrow_only: false,
                permission: "external_directory".into(),
                pattern: format!("{dir}/*"),
                action: Action::Allow,
            };
            let agent_dir = context.agent_dir.to_string_lossy().into_owned();
            // Render the memory root from its parent's string form: `Path::join` would emit a
            // backslash on Windows and mix separators with the sibling patterns above.
            let memory_parent = context.agent_dir.parent().map_or_else(
                || agent_dir.clone(),
                |dir| dir.to_string_lossy().into_owned(),
            );
            let memory = format!("{memory_parent}/memory");
            // The shared system temp root (`context.temp_dir`) is deliberately not allowed: it is not mhc-owned.
            vec![
                rule("*", Action::Allow),
                rule("external_directory", Action::Ask),
                owned(format!("{agent_dir}/sessions")),
                owned(format!("{agent_dir}/cache")),
                owned(format!("{agent_dir}/tmp")),
                owned(memory),
                credential,
            ]
        }
        PermissionPresetName::Workspace
        | PermissionPresetName::AcceptEdits
        | PermissionPresetName::ReadOnly => {
            let mut rules = vec![
                rule("*", Action::Ask),
                rule("read", Action::Allow),
                rule("list", Action::Allow),
                rule("grep", Action::Allow),
                rule(
                    "edit",
                    if preset != PermissionPresetName::ReadOnly {
                        Action::Allow
                    } else {
                        Action::Ask
                    },
                ),
                rule(
                    "bash",
                    if preset == PermissionPresetName::Workspace {
                        Action::Allow
                    } else {
                        Action::Ask
                    },
                ),
                rule("external_directory", Action::Ask),
            ];
            if preset != PermissionPresetName::ReadOnly {
                rules.push(credential);
            }
            rules
        }
    }
}
pub fn merge(rulesets: &[&[Rule]]) -> Ruleset {
    rulesets
        .iter()
        .flat_map(|rules| rules.iter().cloned())
        .collect()
}
/// deny > ask > allow.
pub fn restrictiveness(action: Action) -> u8 {
    match action {
        Action::Allow => 0,
        Action::Ask => 1,
        Action::Deny => 2,
    }
}

/// Last match wins over `ruleset`, except that a narrow-only rule (an untrusted project's, senpi#8333) takes effect
/// only where it is stricter than what the rules before it decide (or where none of them matched); rules after it
/// (the CLI's) still override it as before. `decide` answers with the index of its match, so a rule it made up
/// (the fail-closed default) is never mistaken for one of the rules it was given.
pub fn last_match_narrowed(
    ruleset: &[Rule],
    decide: impl Fn(&[Rule]) -> Option<usize>,
) -> Option<usize> {
    let marks: Vec<bool> = ruleset.iter().map(|rule| rule.narrow_only).collect();
    let Some(first) = marks.iter().position(|mark| *mark) else {
        return decide(ruleset);
    };
    let last = marks.iter().rposition(|mark| *mark).unwrap_or(first);
    let indices = |keep: &dyn Fn(usize) -> bool| {
        (0..ruleset.len())
            .filter(|index| keep(*index))
            .collect::<Vec<usize>>()
    };
    let after = indices(&|index| index > last && !marks[index]);
    if let Some(index) = decide(&collect(ruleset, &after)) {
        return after.get(index).copied();
    }
    let before = indices(&|index| index < first);
    let narrowing = indices(&|index| marks[index]);
    let earlier = decide(&collect(ruleset, &before)).and_then(|index| before.get(index).copied());
    let Some(project) =
        decide(&collect(ruleset, &narrowing)).and_then(|index| narrowing.get(index).copied())
    else {
        return earlier;
    };
    let Some(earlier) = earlier else {
        return Some(project);
    };
    if restrictiveness(ruleset[project].action) > restrictiveness(ruleset[earlier].action) {
        Some(project)
    } else {
        Some(earlier)
    }
}

fn collect(ruleset: &[Rule], indices: &[usize]) -> Vec<Rule> {
    indices
        .iter()
        .map(|index| ruleset[*index].clone())
        .collect()
}

pub fn disabled(tools: &[String], ruleset: &[Rule]) -> BTreeSet<String> {
    tools
        .iter()
        .filter(|tool| {
            let permission = if EDIT_TOOLS.contains(&tool.as_str()) {
                "edit"
            } else {
                tool.as_str()
            };
            last_match_narrowed(ruleset, |rules| {
                rules
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, rule)| wildcard::matches(permission, &rule.permission))
                    .map(|(index, _)| index)
            })
            .is_some_and(|index| {
                let rule = &ruleset[index];
                rule.pattern == "*" && rule.action == Action::Deny
            })
        })
        .cloned()
        .collect()
}
