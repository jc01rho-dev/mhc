//! Port of test/permission/6509-unresolvable-external-path.test.ts (senpi#6509): a quoted bash argument that
//! starts with "/" is classified as a path. When the walk cannot resolve it (a first segment over 255 bytes fails
//! with ENAMETOOLONG; a Windows network root fails its lstat), the decision used to answer "ask" before any rule
//! was evaluated, so full-access and an explicit external_directory=allow still asked.
#![cfg(unix)]

use maho_core::settings_manager::{
    InMemorySettingsStorage, SettingsManager, SettingsScope, SettingsStorage,
};
use maho_ext_permission_system::{
    config::rules_for_preset,
    events::PermissionEventEmitter,
    parsers::create_builtin_parser_registry,
    service::{DecisionOptions, PermissionService},
    settings::resolve_permission_config,
    types::*,
};
use serde_json::json;
use std::{
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
};

fn reply() -> String {
    format!(
        "/reply {}",
        "Thanks for the detailed report, it made this quick to pin down. ".repeat(5)
    )
}
fn external_rule(pattern: &str, action: Action) -> Rule {
    Rule {
        preset: false,
        narrow_only: false,
        permission: "external_directory".into(),
        pattern: pattern.into(),
        action,
    }
}
fn allow_external() -> Rule {
    external_rule("*", Action::Allow)
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    cwd: PathBuf,
}
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("root");
    let root = std::fs::canonicalize(dir.path()).expect("canonical root");
    let cwd = root.join("workspace");
    std::fs::create_dir(&cwd).expect("cwd");
    Fixture {
        _dir: dir,
        root,
        cwd,
    }
}

/// Parse and decide one bash call the way the tool_call hook does: the external_directory request, decided per
/// pattern with its rule aliases, most restrictive wins.
fn decide_bash_with_preset(
    rules: Ruleset,
    command: &str,
    f: &Fixture,
    preset: Option<ActivePermissionPreset>,
) -> (Action, Vec<String>) {
    decide_bash_bound(rules, command, f, preset, false)
}
fn decide_bash_bound(
    rules: Ruleset,
    command: &str,
    f: &Fixture,
    preset: Option<ActivePermissionPreset>,
    preset_bound: bool,
) -> (Action, Vec<String>) {
    let request = create_builtin_parser_registry()
        .parse(
            "bash",
            &json!({ "command": command }),
            (f.cwd.as_path(), f.root.as_path()),
        )
        .into_iter()
        .find(|request| request.permission == "external_directory")
        .unwrap_or_else(|| panic!("no external_directory request for: {command}"));
    let service =
        PermissionService::with_preset(rules, vec![], PermissionEventEmitter::default(), preset);
    let options = DecisionOptions {
        rule_aliases: request.rule_aliases.clone(),
        original_paths: request.original_paths.clone(),
        preset_bound,
        ..Default::default()
    };
    let mut action = Action::Allow;
    for pattern in &request.patterns {
        match service
            .decide("external_directory", pattern, &options)
            .action
        {
            Action::Deny => {
                action = Action::Deny;
                break;
            }
            Action::Ask => action = Action::Ask,
            Action::Allow => {}
        }
    }
    (action, request.patterns)
}
fn decide_bash(rules: Ruleset, command: &str, f: &Fixture) -> (Action, Vec<String>) {
    decide_bash_with_preset(rules, command, f, None)
}

#[test]
fn full_access_runs_a_long_quoted_slash_argument_without_asking() {
    // given
    let f = fixture();
    let reply = reply();
    assert!(reply.split('/').nth(1).expect("segment").len() > 255);

    // when
    let (action, patterns) = decide_bash(
        rules_for_preset(PermissionPresetName::FullAccess),
        &format!("echo '{reply}'"),
        &f,
    );

    // then
    assert_eq!(patterns, vec![reply]);
    assert_eq!(action, Action::Allow);
}

#[test]
fn an_external_directory_allow_rule_decides_the_unresolvable_argument() {
    // when: a stricter preset with `--permission external_directory=allow` on top
    let f = fixture();
    let mut rules = rules_for_preset(PermissionPresetName::Workspace);
    rules.push(allow_external());
    let (action, _) = decide_bash(rules, &format!("echo '{}'", reply()), &f);

    // then
    assert_eq!(action, Action::Allow);
}

#[test]
fn a_stricter_preset_still_asks_for_external_paths() {
    // given
    let f = fixture();
    let outside = f.root.join("outside");
    std::fs::create_dir(&outside).expect("outside");

    // when
    let (real, _) = decide_bash(
        rules_for_preset(PermissionPresetName::Workspace),
        &format!("cat {}", outside.join("secret.txt").display()),
        &f,
    );
    let (unresolvable, _) = decide_bash(
        rules_for_preset(PermissionPresetName::Workspace),
        &format!("echo '{}'", reply()),
        &f,
    );

    // then
    assert_eq!(real, Action::Ask);
    assert_eq!(unresolvable, Action::Ask);
}

#[test]
fn a_deny_on_the_directory_a_followed_link_reached_still_applies() {
    // given: <root>/link -> denied, then a component too long to resolve
    let f = fixture();
    let denied = f.root.join("denied");
    std::fs::create_dir(&denied).expect("denied");
    symlink(&denied, f.root.join("link")).expect("link");
    let target = f.root.join("link").join("x".repeat(300));
    let mut rules = rules_for_preset(PermissionPresetName::FullAccess);
    rules.push(external_rule(
        &format!("{}/*", denied.display()),
        Action::Deny,
    ));

    // when
    let (action, _) = decide_bash(rules, &format!("echo '{}'", target.display()), &f);

    // then
    assert_eq!(action, Action::Deny);
}

#[test]
fn a_symlink_loop_can_deny_but_never_allow() {
    // Fork guard for the hop-exhaustion branch: a loop may hide a spelling, so the rules cannot allow it.
    let f = fixture();
    symlink("b", f.root.join("a")).expect("a");
    symlink("a", f.root.join("b")).expect("b");
    let command = format!("echo '{}'", f.root.join("a").join("x").display());

    let (allowed, _) = decide_bash(
        rules_for_preset(PermissionPresetName::FullAccess),
        &command,
        &f,
    );
    let mut rules = rules_for_preset(PermissionPresetName::FullAccess);
    rules.push(external_rule(
        &format!("{}/*", f.root.display()),
        Action::Deny,
    ));
    let (denied, _) = decide_bash(rules, &command, &f);

    assert_eq!(allowed, Action::Ask);
    assert_eq!(denied, Action::Deny);
}

// "judges a Windows network root by its text": the fork cannot force the platform at run time and has no probe
// recorder on the walk; src/external_dir.rs covers `network_root_on` and, on Windows, the text-only classification.
// "never probes a network root while checking the protected approvals store": the platform cannot be forced at run
// time here; src/service_tests.rs covers the text comparison on any host.

#[test]
fn a_request_with_any_incompletely_resolved_path_never_allows_in_either_order() {
    // given: a name too long to resolve (complete) and a symlink loop (incomplete) in one call
    let f = fixture();
    let too_long = f.root.join("x".repeat(300)).display().to_string();
    symlink(f.root.join("loop-b"), f.root.join("loop-a")).expect("loop-a");
    symlink(f.root.join("loop-a"), f.root.join("loop-b")).expect("loop-b");
    let looped = f.root.join("loop-a").join("file").display().to_string();
    // when: the loop may hide a spelling, so neither order may allow
    let (long_first, long_patterns) = decide_bash(
        rules_for_preset(PermissionPresetName::FullAccess),
        &format!("echo '{too_long}' '{looped}'"),
        &f,
    );
    let (loop_first, _) = decide_bash(
        rules_for_preset(PermissionPresetName::FullAccess),
        &format!("echo '{looped}' '{too_long}'"),
        &f,
    );

    // then
    assert_eq!(long_patterns.len(), 2, "{long_patterns:?}");
    assert_eq!(long_first, Action::Ask);
    assert_eq!(loop_first, Action::Ask);
}

/// Restores a temporary folder's mode when the test ends (even on an early return or panic).
struct ModeGuard(PathBuf, u32);
impl Drop for ModeGuard {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
    }
}
/// A folder this user cannot read: `<root>/closed/tool` behind mode 000 (senpi#6825). `None` when the
/// account reads through mode 000 (root), which leaves nothing to test.
fn closed_folder(f: &Fixture) -> Option<(PathBuf, ModeGuard)> {
    let closed = f.root.join("closed");
    std::fs::create_dir(&closed).expect("closed");
    std::fs::write(closed.join("tool"), "x").expect("tool");
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).expect("chmod 000");
    let guard = ModeGuard(closed.clone(), 0o755);
    if std::fs::metadata(closed.join("tool")).is_ok() {
        return None;
    }
    Some((closed, guard))
}
fn settings_manager(global: serde_json::Value, project: serde_json::Value) -> SettingsManager {
    let storage = InMemorySettingsStorage::default();
    storage
        .with_lock(SettingsScope::Global, &mut |_| Some(global.to_string()))
        .expect("global");
    storage
        .with_lock(SettingsScope::Project, &mut |_| Some(project.to_string()))
        .expect("project");
    SettingsManager::from_storage(Box::new(storage), true)
}
/// Decide with the rules and preset a session loads from its settings files and flags.
fn decide_with_settings(
    global: serde_json::Value,
    project: serde_json::Value,
    cli_rules: Ruleset,
    cli_preset: Option<PermissionPresetName>,
    path: &std::path::Path,
    f: &Fixture,
) -> Action {
    let manager = settings_manager(global, project);
    let loaded = resolve_permission_config(&manager, &cli_rules, "/home/user", cli_preset)
        .expect("settings load");
    let preset = ActivePermissionPreset {
        name: loaded.preset,
        layer: loaded.preset_layer,
    };
    decide_bash_with_preset(
        loaded.rules,
        &format!("echo '{}'", path.display()),
        f,
        Some(preset),
    )
    .0
}

// senpi#6825: under full access a path in a folder this user cannot read keeps the allow; any rule that could
// decide the hidden path differently (a deny or an ask), a loop, or another lookup failure still asks.
#[test]
fn full_access_runs_a_path_in_a_folder_closed_to_this_user() {
    let f = fixture();
    let Some((closed, _guard)) = closed_folder(&f) else {
        return;
    };
    let unreadable = closed.join("tool");
    let readable = f.root.join("readable.txt");
    std::fs::write(&readable, "x").expect("readable");
    let full = rules_for_preset(PermissionPresetName::FullAccess);

    for command in [
        format!("echo '{}'", unreadable.display()),
        format!("echo '{}' '{}'", readable.display(), unreadable.display()),
        format!("echo '{}' '{}'", unreadable.display(), readable.display()),
    ] {
        assert_eq!(
            decide_bash(full.clone(), &command, &f).0,
            Action::Allow,
            "{command}"
        );
    }
    let mut with_allow = full;
    with_allow.push(allow_external());
    assert_eq!(
        decide_bash(with_allow, &format!("echo '{}'", unreadable.display()), &f).0,
        Action::Allow
    );
}

#[test]
fn full_access_still_asks_when_a_rule_could_decide_the_hidden_path_differently() {
    let f = fixture();
    let Some((closed, _guard)) = closed_folder(&f) else {
        return;
    };
    let unreadable = closed.join("tool");
    let command = format!("echo '{}'", unreadable.display());
    let full = rules_for_preset(PermissionPresetName::FullAccess);
    let every_tool_deny = Rule {
        preset: false,
        narrow_only: false,
        permission: "*".into(),
        pattern: "/elsewhere/*".into(),
        action: Action::Deny,
    };
    let cases: [(&str, Vec<Rule>); 4] = [
        ("a deny", vec![external_rule("/elsewhere/*", Action::Deny)]),
        ("an ask", vec![external_rule("/elsewhere/*", Action::Ask)]),
        ("a deny for every tool", vec![every_tool_deny]),
        (
            "a deny a later allow overrides",
            vec![
                external_rule("/elsewhere/*", Action::Deny),
                allow_external(),
            ],
        ),
    ];
    for (name, extra) in cases {
        let mut rules = full.clone();
        rules.extend(extra);
        assert_eq!(
            decide_bash(rules, &command, &f).0,
            Action::Ask,
            "still asks when the rules hold {name}"
        );
    }
}

#[test]
fn full_access_still_asks_when_no_rule_allows_every_path() {
    let f = fixture();
    let Some((closed, _guard)) = closed_folder(&f) else {
        return;
    };
    let readable = f.root.join("readable.txt");
    std::fs::write(&readable, "x").expect("readable");
    let rules = vec![external_rule(
        &format!("{}/*", f.root.display()),
        Action::Allow,
    )];

    assert_eq!(
        decide_bash(rules.clone(), &format!("echo '{}'", readable.display()), &f).0,
        Action::Allow
    );
    assert_eq!(
        decide_bash(
            rules,
            &format!("echo '{}'", closed.join("tool").display()),
            &f
        )
        .0,
        Action::Ask
    );
}

#[test]
fn full_access_still_denies_a_path_a_rule_names() {
    let f = fixture();
    let Some((closed, _guard)) = closed_folder(&f) else {
        return;
    };
    let mut rules = rules_for_preset(PermissionPresetName::FullAccess);
    rules.push(external_rule(
        &format!("{}/*", closed.display()),
        Action::Deny,
    ));
    assert_eq!(
        decide_bash(
            rules,
            &format!("echo '{}'", closed.join("tool").display()),
            &f
        )
        .0,
        Action::Deny
    );
}

#[test]
fn full_access_still_asks_for_a_lookup_that_failed_for_another_reason() {
    let f = fixture();
    let Some((closed, _guard)) = closed_folder(&f) else {
        return;
    };
    let unreadable = closed.join("tool");
    symlink("loop-b", f.root.join("loop-a")).expect("loop-a");
    symlink("loop-a", f.root.join("loop-b")).expect("loop-b");
    let looped = f.root.join("loop-a").join("file");
    let full = rules_for_preset(PermissionPresetName::FullAccess);

    for command in [
        format!("echo '{}' '{}'", unreadable.display(), looped.display()),
        format!("echo '{}' '{}'", looped.display(), unreadable.display()),
    ] {
        assert_eq!(
            decide_bash(full.clone(), &command, &f).0,
            Action::Ask,
            "{command}"
        );
    }
}

// senpi#6825: --permission-preset full-access over a stricter permissionPreset keeps asking for an unreadable path
// because the superseded preset's ask rules stay in the rule list. Full access the person chose answers every ask,
// so only a deny can decide a hidden path otherwise; a project's own full-access and auto-bound calls stay strict.
#[test]
fn chosen_full_access_answers_the_asks_of_a_stricter_settings_preset() {
    let f = fixture();
    let Some((closed, _guard)) = closed_folder(&f) else {
        return;
    };
    let unreadable = closed.join("tool");
    let readable = f.root.join("readable.txt");
    std::fs::write(&readable, "x").expect("readable");
    let settings: [(&str, serde_json::Value, serde_json::Value); 3] = [
        (
            "a global preset",
            json!({"permissionPreset":"workspace"}),
            json!({}),
        ),
        (
            "a project preset",
            json!({}),
            json!({"permissionPreset":"workspace"}),
        ),
        (
            "a global ask rule",
            json!({"permission":{"external_directory":"ask"}}),
            json!({}),
        ),
    ];
    for (name, global, project) in settings {
        assert_eq!(
            decide_with_settings(
                global.clone(),
                project.clone(),
                vec![],
                Some(PermissionPresetName::FullAccess),
                &readable,
                &f
            ),
            Action::Allow,
            "{name}"
        );
        assert_eq!(
            decide_with_settings(
                global.clone(),
                project.clone(),
                vec![],
                Some(PermissionPresetName::FullAccess),
                &unreadable,
                &f
            ),
            Action::Allow,
            "{name}"
        );
        assert_eq!(
            decide_with_settings(
                global,
                project,
                vec![external_rule("/elsewhere/*", Action::Deny)],
                Some(PermissionPresetName::FullAccess),
                &unreadable,
                &f
            ),
            Action::Ask,
            "{name} with a deny"
        );
    }
}

#[test]
fn an_auto_bound_call_still_asks_for_an_unreadable_path() {
    let f = fixture();
    let Some((closed, _guard)) = closed_folder(&f) else {
        return;
    };
    let manager = settings_manager(json!({"permissionPreset":"workspace"}), json!({}));
    let loaded = resolve_permission_config(
        &manager,
        &Ruleset::new(),
        "/home/user",
        Some(PermissionPresetName::FullAccess),
    )
    .expect("settings load");
    let preset = ActivePermissionPreset {
        name: loaded.preset,
        layer: loaded.preset_layer,
    };
    let command = format!("echo '{}'", closed.join("tool").display());
    for (preset_bound, expected) in [(false, Action::Allow), (true, Action::Ask)] {
        assert_eq!(
            decide_bash_bound(
                loaded.rules.clone(),
                &command,
                &f,
                Some(preset),
                preset_bound
            )
            .0,
            expected,
            "preset_bound={preset_bound}"
        );
    }
}

#[test]
fn project_full_access_does_not_answer_the_persons_asks() {
    let f = fixture();
    let Some((closed, _guard)) = closed_folder(&f) else {
        return;
    };
    assert_eq!(
        decide_with_settings(
            json!({"permissionPreset":"workspace"}),
            json!({"permissionPreset":"full-access"}),
            vec![],
            None,
            &closed.join("tool"),
            &f
        ),
        Action::Ask
    );
}
