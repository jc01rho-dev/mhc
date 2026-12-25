use maho_core::settings_manager::{
    InMemorySettingsStorage, SettingsManager, SettingsScope, SettingsStorage,
};
use maho_ext_permission_system::{
    evaluate::evaluate,
    events::PermissionEventEmitter,
    service::{DecisionOptions, PermissionService},
    settings::{
        ApprovalSummary, ResolvedPermissionConfig, effective_approval_summary,
        load_permission_settings, load_permission_settings_for, resolve_permission_config,
        resolve_permission_config_for,
    },
    types::{Action, ActivePermissionPreset, PermissionPresetLayer, PermissionPresetName, Rule},
};
use serde_json::json;
fn manager(global: serde_json::Value, project: serde_json::Value) -> SettingsManager {
    let storage = InMemorySettingsStorage::default();
    storage
        .with_lock(SettingsScope::Global, &mut |_| Some(global.to_string()))
        .expect("global");
    storage
        .with_lock(SettingsScope::Project, &mut |_| Some(project.to_string()))
        .expect("project");
    SettingsManager::from_storage(Box::new(storage), true)
}
#[test]
fn default_full_access() {
    let root = tempfile::tempdir().expect("dir");
    let (rules, approved) = load_permission_settings(
        &manager(json!({}), json!({})),
        &[],
        root.path(),
        (root.path(), "/home/user"),
        None,
    )
    .expect("settings");
    assert_eq!(
        evaluate("bash", "rm -rf node_modules", &[&rules]).action,
        Action::Allow
    );
    assert_eq!(
        evaluate("external_directory", "/etc/*", &[&rules]).action,
        Action::Allow
    );
    assert!(approved.is_empty());
}
#[test]
fn explicit_full_access_restores_star_allow() {
    let root = tempfile::tempdir().expect("dir");
    let (rules, _) = load_permission_settings(
        &manager(json!({"permissionPreset":"full-access"}), json!({})),
        &[],
        root.path(),
        (root.path(), "/home/user"),
        None,
    )
    .expect("settings");
    assert_eq!(
        evaluate("external_directory", "/etc/*", &[&rules]).action,
        Action::Allow
    );
    assert_eq!(
        evaluate("credential_file", "/x/auth.json", &[&rules]).action,
        Action::Allow
    );
}
#[test]
fn guarded_name_is_accepted_in_settings() {
    let root = tempfile::tempdir().expect("dir");
    let (rules, _) = load_permission_settings(
        &manager(json!({"permissionPreset":"guarded"}), json!({})),
        &[],
        root.path(),
        (root.path(), "/home/user"),
        None,
    )
    .expect("settings");
    assert_eq!(
        evaluate("external_directory", "/etc/*", &[&rules]).action,
        Action::Ask
    );
}
#[test]
fn explicit_ask() {
    let root = tempfile::tempdir().expect("dir");
    let (rules, _) = load_permission_settings(
        &manager(json!({"permissionPreset":"ask"}), json!({})),
        &[],
        root.path(),
        (root.path(), "/home/user"),
        None,
    )
    .expect("settings");
    assert_eq!(evaluate("bash", "ls", &[&rules]).action, Action::Ask);
}
#[test]
fn auto_preset_loads_as_blanket_ask() {
    let root = tempfile::tempdir().expect("dir");
    let (rules, _) = load_permission_settings(
        &manager(json!({"permissionPreset":"auto"}), json!({})),
        &[],
        root.path(),
        (root.path(), "/home/user"),
        None,
    )
    .expect("settings");
    assert_eq!(
        evaluate("bash", "git status", &[&rules]).action,
        Action::Ask
    );
    assert_eq!(evaluate("read", "README.md", &[&rules]).action, Action::Ask);
}
#[test]
fn a_cli_rule_expands_the_home_directory_like_a_settings_rule() {
    let cli = vec![Rule {
        preset: false,
        narrow_only: false,
        permission: "read".into(),
        pattern: "~/secret/*".into(),
        action: Action::Deny,
    }];
    let config =
        resolve_permission_config(&manager(json!({}), json!({})), &cli, "/home/user", None)
            .expect("settings");
    assert_eq!(
        evaluate("read", "/home/user/secret/key", &[&config.rules]).action,
        Action::Deny
    );
}
#[test]
fn cli_overrides() {
    let root = tempfile::tempdir().expect("dir");
    let cli = vec![Rule {
        preset: false,
        narrow_only: false,
        permission: "bash".into(),
        pattern: "rm *".into(),
        action: Action::Deny,
    }];
    let (rules, _) = load_permission_settings(
        &manager(json!({"permissionPreset":"read-only"}), json!({})),
        &cli,
        root.path(),
        (root.path(), "/home/user"),
        Some(PermissionPresetName::Workspace),
    )
    .expect("settings");
    assert_eq!(
        evaluate("edit", "src/index.ts", &[&rules]).action,
        Action::Allow
    );
    assert_eq!(
        evaluate("bash", "rm -rf node_modules", &[&rules]).action,
        Action::Deny
    );
}
#[test]
fn scope_precedence() {
    let root = tempfile::tempdir().expect("dir");
    let cli = vec![Rule {
        preset: false,
        narrow_only: false,
        permission: "bash".into(),
        pattern: "rm *".into(),
        action: Action::Deny,
    }];
    let (rules, _) = load_permission_settings(
        &manager(
            json!({"permissionPreset":"workspace","permission":{"bash":"deny","edit":"deny"}}),
            json!({"permissionPreset":"read-only","permission":{"edit":"allow"}}),
        ),
        &cli,
        root.path(),
        (root.path(), "/home/user"),
        Some(PermissionPresetName::Workspace),
    )
    .expect("settings");
    for (permission, pattern, expected) in [
        ("read", "README.md", Action::Allow),
        ("edit", "src/index.ts", Action::Allow),
        ("bash", "git status", Action::Allow),
        ("bash", "rm -rf node_modules", Action::Deny),
        ("external_directory", "../outside", Action::Ask),
    ] {
        assert_eq!(evaluate(permission, pattern, &[&rules]).action, expected);
    }
}
#[test]
fn invalid_global() {
    let root = tempfile::tempdir().expect("dir");
    assert!(
        load_permission_settings(
            &manager(json!({"permissionPreset":"dangerous"}), json!({})),
            &[],
            root.path(),
            (root.path(), "/home/user"),
            None
        )
        .is_err()
    );
}
#[test]
fn invalid_project() {
    let root = tempfile::tempdir().expect("dir");
    assert!(
        load_permission_settings(
            &manager(json!({}), json!({"permissionPreset":"dangerous"})),
            &[],
            root.path(),
            (root.path(), "/home/user"),
            None
        )
        .is_err()
    );
}
#[test]
fn child_propagation_preset_is_only_the_explicit_non_default_one() {
    let effective = |manager: &SettingsManager, cli| {
        maho_ext_permission_system::settings::explicit_non_default_preset(manager, cli, true)
    };
    assert_eq!(effective(&manager(json!({}), json!({})), None), None);
    assert_eq!(
        effective(
            &manager(json!({"permissionPreset":"full-access"}), json!({})),
            None
        ),
        None
    );
    assert_eq!(
        effective(
            &manager(json!({"permissionPreset":"guarded"}), json!({})),
            None
        ),
        Some(PermissionPresetName::Guarded)
    );
    assert_eq!(
        effective(
            &manager(
                json!({"permissionPreset":"guarded"}),
                json!({"permissionPreset":"ask"})
            ),
            None
        ),
        Some(PermissionPresetName::Ask)
    );
    assert_eq!(
        effective(
            &manager(json!({"permissionPreset":"guarded"}), json!({})),
            Some(PermissionPresetName::Workspace)
        ),
        Some(PermissionPresetName::Workspace)
    );
    assert_eq!(
        effective(
            &manager(json!({"permissionPreset":"guarded"}), json!({})),
            Some(PermissionPresetName::FullAccess)
        ),
        None
    );
}

fn summary(
    global: serde_json::Value,
    cli: &[Rule],
    preset: Option<PermissionPresetName>,
) -> ApprovalSummary {
    effective_approval_summary(
        &resolve_permission_config(&manager(global, json!({})), cli, "/home/user", preset)
            .expect("resolved"),
    )
}
#[test]
fn approval_summary_maps_presets_and_rules() {
    assert_eq!(summary(json!({}), &[], None), ApprovalSummary::Never);
    assert_eq!(
        summary(json!({"permissionPreset":"guarded"}), &[], None),
        ApprovalSummary::OnRequest
    );
    assert_eq!(
        summary(json!({"permissionPreset":"full-access"}), &[], None),
        ApprovalSummary::Never
    );
    assert_eq!(
        summary(json!({"permissionPreset":"read-only"}), &[], None),
        ApprovalSummary::Untrusted
    );
    assert_eq!(
        summary(
            json!({"permissionPreset":"full-access"}),
            &[],
            Some(PermissionPresetName::Ask)
        ),
        ApprovalSummary::Untrusted
    );
    assert_eq!(
        summary(json!({}), &[], Some(PermissionPresetName::FullAccess)),
        ApprovalSummary::Never
    );
}

/// senpi#8324: the project file is read, and the session's own trust decision decides whether its preset may widen.
fn clamped(
    global: serde_json::Value,
    project: serde_json::Value,
    project_trusted: bool,
) -> ResolvedPermissionConfig {
    let root = tempfile::tempdir().expect("dir");
    let (resolved, approved) = load_permission_settings_for(
        &manager(global, project),
        &[],
        root.path(),
        (root.path(), "/home/user"),
        None,
        project_trusted,
    )
    .expect("settings");
    assert!(approved.is_empty());
    resolved
}
#[test]
fn untrusted_full_access_over_global_workspace_keeps_its_asks_with_a_notice() {
    let loaded = clamped(
        json!({"permissionPreset":"workspace"}),
        json!({"permissionPreset":"full-access"}),
        false,
    );
    assert_eq!(loaded.preset, PermissionPresetName::Workspace);
    assert_eq!(
        evaluate("webfetch", "target-1", &[&loaded.rules]).action,
        Action::Ask
    );
    assert_eq!(
        loaded.notice.as_deref(),
        Some(
            "Project permission preset \"full-access\" ignored: the project is not trusted, and that preset allows more than your preset \"workspace\"."
        )
    );
}
#[test]
fn the_session_reports_the_clamped_preset_too() {
    let resolved = resolve_permission_config_for(
        &manager(
            json!({"permissionPreset":"workspace"}),
            json!({"permissionPreset":"full-access"}),
        ),
        &[],
        "/home/user",
        None,
        false,
    )
    .expect("resolved");
    assert_eq!(resolved.preset, PermissionPresetName::Workspace);
}
#[test]
fn an_incomparable_untrusted_preset_is_clamped() {
    let loaded = clamped(
        json!({"permissionPreset":"accept-edits"}),
        json!({"permissionPreset":"auto"}),
        false,
    );
    assert_eq!(loaded.preset, PermissionPresetName::AcceptEdits);
    assert!(
        loaded
            .notice
            .as_deref()
            .is_some_and(|notice| notice.contains("\"auto\""))
    );
}
#[test]
fn children_inherit_an_untrusted_projects_narrowing_but_never_its_widening() {
    use maho_ext_permission_system::settings::explicit_non_default_preset;
    let narrowing = manager(
        json!({"permissionPreset":"workspace"}),
        json!({"permissionPreset":"read-only"}),
    );
    assert_eq!(
        explicit_non_default_preset(&narrowing, None, false),
        Some(PermissionPresetName::ReadOnly)
    );
    let widening = manager(
        json!({"permissionPreset":"workspace"}),
        json!({"permissionPreset":"full-access"}),
    );
    assert_eq!(
        explicit_non_default_preset(&widening, None, false),
        Some(PermissionPresetName::Workspace)
    );
    assert_eq!(explicit_non_default_preset(&widening, None, true), None);
}
#[test]
fn an_untrusted_project_keeps_only_its_deny_rules() {
    let loaded = clamped(
        json!({"permission":{"webfetch":"deny"}}),
        json!({"permission":{"webfetch":"allow","bash":"deny"}}),
        false,
    );
    assert_eq!(
        evaluate("webfetch", "target-1", &[&loaded.rules]).action,
        Action::Deny
    );
    assert_eq!(
        evaluate("bash", "ls", &[&loaded.rules]).action,
        Action::Deny
    );
    assert!(
        loaded
            .notice
            .as_deref()
            .is_some_and(|notice| notice.contains("webfetch") && !notice.contains("bash"))
    );
}
#[test]
fn an_untrusted_projects_unparsable_settings_are_ignored_with_a_notice() {
    for project in [
        json!({"permissionPreset":"bogus"}),
        json!({"permissionPreset":3}),
        json!({"permission":{"bash":42}}),
    ] {
        let resolved = resolve_permission_config_for(
            &manager(json!({"permissionPreset":"workspace"}), project.clone()),
            &[],
            "/home/user",
            None,
            false,
        )
        .expect("an untrusted project cannot fail resolution");
        assert_eq!(
            resolved.preset,
            PermissionPresetName::Workspace,
            "{project}"
        );
        assert!(
            resolved.notice.as_deref().is_some_and(|notice| {
                notice.starts_with(
                    "Project permission setting ignored because the project is not trusted: ",
                ) || notice
                    .starts_with("Permission rules with an unknown action were treated as \"ask\"")
            }),
            "{project}: {:?}",
            resolved.notice
        );
        // A trusted project's settings are honoured: a bogus preset still fails, while a non-canonical action
        // fails closed to ask instead (senpi#8338).
        let trusted = resolve_permission_config_for(
            &manager(json!({"permissionPreset":"workspace"}), project.clone()),
            &[],
            "/home/user",
            None,
            true,
        );
        if project.get("permission").is_some() {
            let trusted = trusted.expect("a trusted project's action is not fatal");
            assert_eq!(
                evaluate("bash", "ls", &[&trusted.rules]).action,
                Action::Ask,
                "{project}"
            );
        } else {
            assert!(
                trusted.is_err(),
                "a trusted project's {project} still fails"
            );
        }
    }
}
#[test]
fn an_untrusted_projects_valid_deny_survives_its_unparsable_preset() {
    let resolved = resolve_permission_config_for(
        &manager(
            json!({}),
            json!({"permissionPreset":"bogus","permission":{"bash":"deny"}}),
        ),
        &[],
        "/home/user",
        None,
        false,
    )
    .expect("resolved");
    assert_eq!(
        evaluate("bash", "ls", &[&resolved.rules]).action,
        Action::Deny
    );
}
#[test]
fn an_untrusted_projects_preset_does_not_undo_the_persons_own_rules() {
    let global = json!({"permissionPreset":"guarded","permission":{"webfetch":"deny"}});
    let project = json!({"permissionPreset":"workspace"});

    let untrusted = clamped(global.clone(), project.clone(), false);
    let trusted = clamped(global, project, true);

    assert_eq!(
        evaluate("webfetch", "target-1", &[&untrusted.rules]).action,
        Action::Deny
    );
    assert_eq!(untrusted.notice, None);
    assert_eq!(
        evaluate("webfetch", "target-1", &[&trusted.rules]).action,
        Action::Ask
    );
}
#[test]
fn a_trusted_project_applies_all_its_rules() {
    let loaded = clamped(
        json!({"permission":{"webfetch":"deny"}}),
        json!({"permission":{"webfetch":"allow"}}),
        true,
    );
    assert_eq!(
        evaluate("webfetch", "target-1", &[&loaded.rules]).action,
        Action::Allow
    );
    assert_eq!(loaded.notice, None);
}
#[test]
fn a_trusted_project_may_widen_the_persons_preset() {
    let loaded = clamped(
        json!({"permissionPreset":"workspace"}),
        json!({"permissionPreset":"full-access"}),
        true,
    );
    assert_eq!(loaded.preset, PermissionPresetName::FullAccess);
    assert_eq!(
        evaluate("webfetch", "target-1", &[&loaded.rules]).action,
        Action::Allow
    );
    assert_eq!(loaded.notice, None);
}
#[test]
fn an_untrusted_project_may_narrow_a_global_workspace_to_read_only() {
    let loaded = clamped(
        json!({"permissionPreset":"workspace"}),
        json!({"permissionPreset":"read-only"}),
        false,
    );
    assert_eq!(loaded.preset, PermissionPresetName::ReadOnly);
    assert_eq!(
        evaluate("edit", "target-1", &[&loaded.rules]).action,
        Action::Ask
    );
    assert_eq!(loaded.notice, None);
}
#[test]
fn an_untrusted_project_may_narrow_the_default_fallback_to_workspace() {
    let loaded = clamped(json!({}), json!({"permissionPreset":"workspace"}), false);
    assert_eq!(loaded.preset, PermissionPresetName::Workspace);
    assert_eq!(
        evaluate("webfetch", "target-1", &[&loaded.rules]).action,
        Action::Ask
    );
    assert_eq!(loaded.notice, None);
}
#[test]
fn presets_within_is_a_partial_order() {
    use maho_ext_permission_system::config::preset_within;
    assert!(preset_within(
        PermissionPresetName::ReadOnly,
        PermissionPresetName::Workspace
    ));
    assert!(preset_within(
        PermissionPresetName::Workspace,
        PermissionPresetName::Guarded
    ));
    assert!(!preset_within(
        PermissionPresetName::Guarded,
        PermissionPresetName::Workspace
    ));
    assert!(!preset_within(
        PermissionPresetName::Auto,
        PermissionPresetName::AcceptEdits
    ));
    assert!(!preset_within(
        PermissionPresetName::AcceptEdits,
        PermissionPresetName::Auto
    ));
}

/// senpi#8333: an untrusted project's rules may only narrow. Its allow rules are dropped and named, its ask and deny
/// rules apply only where stricter than the person's layers, and a trusted project keeps every rule.
#[test]
fn an_untrusted_projects_ask_cannot_loosen_the_persons_deny() {
    let loaded = clamped(
        json!({"permissionPreset":"workspace","permission":{"bash":"deny"}}),
        json!({"permission":{"bash":"ask"}}),
        false,
    );
    assert_eq!(
        evaluate("bash", "rm -rf /", &[&loaded.rules]).action,
        Action::Deny
    );
    assert!(
        maho_ext_permission_system::config::disabled(&["bash".to_string()], &loaded.rules)
            .contains("bash")
    );
}
#[test]
fn an_untrusted_projects_ask_still_narrows_a_preset_allow() {
    let loaded = clamped(
        json!({"permissionPreset":"workspace"}),
        json!({"permission":{"bash":"ask"}}),
        false,
    );
    assert_eq!(evaluate("bash", "ls", &[&loaded.rules]).action, Action::Ask);
    assert_eq!(loaded.notice, None);
}
#[test]
fn a_trusted_projects_ask_still_replaces_the_persons_deny() {
    let loaded = clamped(
        json!({"permissionPreset":"workspace","permission":{"bash":"deny"}}),
        json!({"permission":{"bash":"ask"}}),
        true,
    );
    assert_eq!(evaluate("bash", "ls", &[&loaded.rules]).action, Action::Ask);
    assert!(
        !maho_ext_permission_system::config::disabled(&["bash".to_string()], &loaded.rules)
            .contains("bash")
    );
}
#[test]
fn the_persons_cli_rules_still_decide_over_an_untrusted_projects_deny() {
    let root = tempfile::tempdir().expect("dir");
    let cli = vec![Rule {
        preset: false,
        narrow_only: false,
        permission: "bash".into(),
        pattern: "*".into(),
        action: Action::Allow,
    }];
    let (loaded, _) = load_permission_settings_for(
        &manager(json!({}), json!({"permission":{"bash":"deny"}})),
        &cli,
        root.path(),
        (root.path(), "/home/user"),
        None,
        false,
    )
    .expect("settings");
    assert_eq!(
        evaluate("bash", "ls", &[&loaded.rules]).action,
        Action::Allow
    );
    assert!(
        !maho_ext_permission_system::config::disabled(&["bash".to_string()], &loaded.rules)
            .contains("bash")
    );
}
#[test]
fn a_non_canonical_action_fails_closed_to_ask_with_a_notice() {
    for value in [json!("Allow"), json!(true), json!("allow ")] {
        // Both shapes a settings `permission` entry can take: a bare action and a pattern map.
        for global in [
            json!({"permissionPreset":"read-only","permission":{"bash":value}}),
            json!({"permissionPreset":"read-only","permission":{"bash":{"*":value}}}),
        ] {
            let loaded = clamped(global, json!({}), true);
            assert_eq!(
                evaluate("bash", "ls", &[&loaded.rules]).action,
                Action::Ask,
                "{value}"
            );
            let notice = loaded.notice.expect("notice");
            assert!(notice.contains("global bash"), "{notice}");
            assert!(notice.contains(&value.to_string()), "{notice}");
        }
    }
}
#[test]
fn a_trusted_projects_non_canonical_action_fails_closed_too() {
    let loaded = clamped(
        json!({"permissionPreset":"read-only"}),
        json!({"permission":{"bash":{"*":true}}}),
        true,
    );
    assert_eq!(evaluate("bash", "ls", &[&loaded.rules]).action, Action::Ask);
    assert!(
        loaded
            .notice
            .as_deref()
            .is_some_and(|notice| notice.contains("project bash"))
    );
}
#[test]
fn a_trusted_projects_canonical_rules_keep_their_actions() {
    let loaded = clamped(
        json!({"permissionPreset":"read-only"}),
        json!({"permission":{"bash":{"*":"allow","rm *":"deny","git *":"ask"}}}),
        true,
    );
    assert_eq!(
        evaluate("bash", "ls", &[&loaded.rules]).action,
        Action::Allow
    );
    assert_eq!(
        evaluate("bash", "rm -rf x", &[&loaded.rules]).action,
        Action::Deny
    );
    assert_eq!(
        evaluate("bash", "git push", &[&loaded.rules]).action,
        Action::Ask
    );
    assert_eq!(loaded.notice, None);
}

/// senpi#8333: an untrusted project's allow rules are dropped and named `permission: pattern`, and the notice says
/// only that allow rules cannot run anything without a prompt.
#[test]
fn an_untrusted_projects_allow_rules_are_ignored_and_named() {
    let loaded = clamped(
        json!({}),
        json!({"permission":{"webfetch":"allow","bash":{"rm *":"allow"}}}),
        false,
    );
    let notice = loaded.notice.expect("notice");
    assert!(
        notice.starts_with(
            "Project permission rules ignored: the project is not trusted, so its allow rules ("
        ),
        "{notice}"
    );
    assert!(notice.contains("webfetch: \"*\""), "{notice}");
    assert!(notice.contains("bash: \"rm *\""), "{notice}");
    assert!(
        notice.ends_with(") cannot run anything without a prompt."),
        "{notice}"
    );
    assert!(
        loaded
            .rules
            .iter()
            .all(|rule| !rule.narrow_only || rule.action != Action::Allow),
        "no project allow survives as a narrow-only rule"
    );
    assert!(
        !loaded
            .rules
            .iter()
            .any(|rule| rule.permission == "bash" && rule.pattern == "rm *"),
        "the dropped allow is not in the ruleset at all"
    );
}
/// An untrusted project's allow never lifts the person's deny.
#[test]
fn an_untrusted_projects_allow_does_not_lift_a_persons_deny() {
    let loaded = clamped(
        json!({"permissionPreset":"ask","permission":{"webfetch":"deny"}}),
        json!({"permission":{"webfetch":"allow"}}),
        false,
    );
    assert_eq!(
        evaluate("webfetch", "target-1", &[&loaded.rules]).action,
        Action::Deny
    );
}
/// senpi#8338: an untrusted project's non-canonical action becomes a narrow-only `ask`, so it cannot loosen a deny.
#[test]
fn an_untrusted_projects_non_canonical_action_cannot_loosen_a_deny() {
    let loaded = clamped(
        json!({"permissionPreset":"workspace","permission":{"bash":"deny"}}),
        json!({"permission":{"bash":"Allow"}}),
        false,
    );
    assert_eq!(
        evaluate("bash", "ls", &[&loaded.rules]).action,
        Action::Deny,
        "the project's unreadable action fails closed to ask, which is still weaker than the person's deny"
    );
    assert!(
        maho_ext_permission_system::config::disabled(&["bash".to_string()], &loaded.rules)
            .contains("bash")
    );
    assert!(
        loaded
            .notice
            .as_deref()
            .is_some_and(|notice| notice.contains("project bash")),
        "the unreadable action is still named"
    );
}
/// MEDIUM: a project-wide deny disables the tool even when the person's rules end with a pattern deny.
#[test]
fn an_untrusted_projects_tool_wide_deny_disables_under_a_pattern_deny() {
    let loaded = clamped(
        json!({"permissionPreset":"workspace","permission":{"bash":{"*":"allow","rm *":"deny"}}}),
        json!({"permission":{"bash":"deny"}}),
        false,
    );
    assert_eq!(
        evaluate("bash", "ls", &[&loaded.rules]).action,
        Action::Deny
    );
    assert!(
        maho_ext_permission_system::config::disabled(&["bash".to_string()], &loaded.rules)
            .contains("bash")
    );
}
/// HIGH: through the whole settings pipeline, the person's deny stands against a project ask on every decision path,
/// including a bound `auto` preset whose `autoApproveAsk` would approve a preset ask.
#[test]
fn the_persons_deny_stands_against_a_project_ask() {
    let loaded = clamped(
        json!({"permissionPreset":"auto","permission":{"bash":"deny"}}),
        json!({"permission":{"bash":"ask"}}),
        false,
    );
    let service = PermissionService::with_preset(
        loaded.rules,
        vec![],
        PermissionEventEmitter::default(),
        Some(ActivePermissionPreset {
            name: PermissionPresetName::Auto,
            layer: PermissionPresetLayer::Global,
        }),
    );
    for options in [
        DecisionOptions::default(),
        DecisionOptions {
            auto_approve_ask: true,
            ..Default::default()
        },
        DecisionOptions {
            preset_bound: true,
            approve_blanket_ask: true,
            ..Default::default()
        },
        DecisionOptions {
            preset_bound: true,
            auto_approve_ask: true,
            ..Default::default()
        },
    ] {
        assert_eq!(
            service.decide("bash", "ls", &options).action,
            Action::Deny,
            "{options:?}"
        );
    }
}
/// LOW: `null` is malformed in every position, so both shapes still fail the parse instead of becoming `ask`.
#[test]
fn a_null_action_fails_the_parse_in_both_positions() {
    for project in [
        json!({"permission":{"bash":null}}),
        json!({"permission":{"bash":{"*":null}}}),
    ] {
        let resolved = resolve_permission_config_for(
            &manager(json!({}), project.clone()),
            &[],
            "/home/user",
            None,
            true,
        );
        assert!(resolved.is_err(), "{project} should fail the parse");
    }
}
