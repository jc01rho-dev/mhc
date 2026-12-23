//! Port of test/permission/6509-unresolvable-external-path.test.ts (senpi#6509): a quoted bash argument that
//! starts with "/" is classified as a path. When the walk cannot resolve it (a first segment over 255 bytes fails
//! with ENAMETOOLONG; a Windows network root fails its lstat), the decision used to answer "ask" before any rule
//! was evaluated, so full-access and an explicit external_directory=allow still asked.
#![cfg(unix)]

use maho_ext_permission_system::{
    config::rules_for_preset,
    events::PermissionEventEmitter,
    parsers::create_builtin_parser_registry,
    service::{DecisionOptions, PermissionService},
    types::*,
};
use serde_json::json;
use std::{os::unix::fs::symlink, path::PathBuf};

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
fn decide_bash(rules: Ruleset, command: &str, f: &Fixture) -> (Action, Vec<String>) {
    let request = create_builtin_parser_registry()
        .parse(
            "bash",
            &json!({ "command": command }),
            (f.cwd.as_path(), f.root.as_path()),
        )
        .into_iter()
        .find(|request| request.permission == "external_directory")
        .unwrap_or_else(|| panic!("no external_directory request for: {command}"));
    let service = PermissionService::new(rules, vec![], PermissionEventEmitter::default());
    let options = DecisionOptions {
        rule_aliases: request.rule_aliases.clone(),
        original_paths: request.original_paths.clone(),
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
