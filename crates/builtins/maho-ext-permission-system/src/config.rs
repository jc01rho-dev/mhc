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
    expand_on(path, home, cfg!(windows))
}
/// [`expand`] with the platform named: only Windows reads `~\` as the home directory.
pub fn expand_on(path: &str, home: &str, windows: bool) -> String {
    if path == "~" {
        return home.into();
    }
    if let Some(suffix) = path
        .strip_prefix('~')
        .filter(|suffix| suffix.starts_with('/') || (windows && suffix.starts_with('\\')))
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

/// The end of the maximal run of one kind starting at `start` in `ruleset`: a plain run (the person's rules) and a
/// narrow-only run (an untrusted project's, senpi#8333) never share a run.
fn run_end(ruleset: &[Rule], start: usize) -> usize {
    let narrow = ruleset[start].narrow_only;
    ruleset[start..]
        .iter()
        .position(|rule| rule.narrow_only != narrow)
        .map_or(ruleset.len(), |offset| start + offset)
}

/// The last match of one narrow-only run that may actually decide. An `Allow` inside a narrow run can never decide,
/// so the run's own last match is looked for before it: a run holding `[deny, allow]` still denies.
fn narrow_match(
    ruleset: &[Rule],
    start: usize,
    end: usize,
    decide: &impl Fn(&[Rule]) -> Option<usize>,
) -> Option<usize> {
    let mut end = end;
    while end > start {
        let matched = decide(&ruleset[start..end])?;
        let index = start + matched;
        if ruleset[index].action != Action::Allow {
            return Some(index);
        }
        if matched == 0 {
            return None;
        }
        end = index;
    }
    None
}

/// Last match wins over `ruleset`, except that a narrow-only rule (an untrusted project's, senpi#8333) takes effect
/// only where it is stricter than what the rules before it decide (or where none of them matched); rules after it
/// (the CLI's) still override it as before. `decide` answers with the index of its match, so a rule it made up
/// (the fail-closed default) is never mistaken for one of the rules it was given.
///
/// The rules are read as runs of one kind. A plain run decides as it always did. A narrow-only run may only tighten
/// the result so far: it applies only when its own last match is stricter than that result, so a narrow `Ask` never
/// relaxes an earlier `Deny` and a narrow `Allow` decides nothing at all. A rule the caller made up (no match) is
/// never `Allow`, so the fail-closed default stays reachable.
pub fn last_match_narrowed(
    ruleset: &[Rule],
    decide: impl Fn(&[Rule]) -> Option<usize>,
) -> Option<usize> {
    if !ruleset.iter().any(|rule| rule.narrow_only) {
        return decide(ruleset);
    }
    let mut current: Option<usize> = None;
    let mut start = 0;
    while start < ruleset.len() {
        let narrow = ruleset[start].narrow_only;
        let end = run_end(ruleset, start);
        let matched = if narrow {
            narrow_match(ruleset, start, end, &decide)
        } else {
            decide(&ruleset[start..end]).map(|matched| start + matched)
        };
        if let Some(index) = matched
            && (!narrow
                || current.is_none_or(|current| {
                    restrictiveness(ruleset[index].action)
                        > restrictiveness(ruleset[current].action)
                }))
        {
            current = Some(index);
        }
        start = end;
    }
    current
}

/// The tools a whole-tool `Deny` (`pattern: "*"`) leaves with nothing to ask for. The decision is per run, over
/// every rule matching the tool (its pattern is not filtered, so a pattern `Deny` is seen too): a plain run decides
/// as it always did, and a narrow-only run (an untrusted project's) may only turn a still-enabled tool off. As in
/// [`last_match_narrowed`], a narrow `Allow` decides nothing, so it never hides the narrow `Deny` before it.
pub fn disabled(tools: &[String], ruleset: &[Rule]) -> BTreeSet<String> {
    let mut disabled = BTreeSet::new();
    for tool in tools {
        let permission = if EDIT_TOOLS.contains(&tool.as_str()) {
            "edit"
        } else {
            tool.as_str()
        };
        let mut off = false;
        let mut start = 0;
        while start < ruleset.len() {
            let narrow = ruleset[start].narrow_only;
            let end = run_end(ruleset, start);
            if let Some(rule) = ruleset[start..end].iter().rev().find(|rule| {
                (!narrow || rule.action != Action::Allow)
                    && wildcard::matches(permission, &rule.permission)
            }) {
                let denies_all = rule.pattern == "*" && rule.action == Action::Deny;
                if narrow {
                    off = off || denies_all;
                } else {
                    off = denies_all;
                }
            }
            start = end;
        }
        if off {
            disabled.insert(tool.clone());
        }
    }
    disabled
}
