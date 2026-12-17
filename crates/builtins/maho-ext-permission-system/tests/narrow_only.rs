//! senpi#8333: an untrusted project's rules are narrow-only. Wherever the layers before them already decide, they
//! may only make the outcome stricter: a `Deny` is never relaxed to `Ask` or `Allow`, and `Allow` never widens a
//! fail-closed default. Covers `config::last_match_narrowed`, `config::disabled` and the `PermissionService`
//! decision paths (`preset_bound` and the plain one).
use maho_ext_permission_system::{
    config::{disabled, last_match_narrowed, restrictiveness, rules_for_preset},
    events::PermissionEventEmitter,
    service::{DecisionOptions, PermissionService},
    types::{
        Action, ActivePermissionPreset, PermissionPresetLayer, PermissionPresetName, Rule, Ruleset,
    },
};

fn rule(permission: &str, pattern: &str, action: Action) -> Rule {
    Rule {
        preset: false,
        narrow_only: false,
        permission: permission.into(),
        pattern: pattern.into(),
        action,
    }
}
/// A rule an untrusted project's settings produce: narrow-only, never widening.
fn narrow(permission: &str, pattern: &str, action: Action) -> Rule {
    Rule {
        narrow_only: true,
        ..rule(permission, pattern, action)
    }
}
/// A rule a preset builder produces: provenance `preset` set.
fn preset_rule(permission: &str, pattern: &str, action: Action) -> Rule {
    Rule {
        preset: true,
        ..rule(permission, pattern, action)
    }
}
fn service(
    rules: Ruleset,
    name: PermissionPresetName,
    layer: PermissionPresetLayer,
) -> PermissionService {
    PermissionService::with_preset(
        rules,
        vec![],
        PermissionEventEmitter::default(),
        Some(ActivePermissionPreset { name, layer }),
    )
}
/// The index of the last `bash` rule, the `decide` closure `evaluate` uses.
fn last_bash(rules: &[Rule]) -> Option<usize> {
    rules.iter().rposition(|rule| rule.permission == "bash")
}
/// Every decision shape a caller can ask a service for.
fn option_shapes() -> [DecisionOptions; 4] {
    [
        DecisionOptions::default(),
        DecisionOptions {
            auto_approve_ask: true,
            ..Default::default()
        },
        DecisionOptions {
            preset_bound: true,
            ..Default::default()
        },
        DecisionOptions {
            preset_bound: true,
            auto_approve_ask: true,
            ..Default::default()
        },
    ]
}

/// HIGH: a preset-layer `Deny` is never relaxed by the untrusted project's narrow-only `Ask`, on any decision path.
#[test]
fn a_preset_deny_is_never_relaxed_by_a_project_ask() {
    let rules = vec![
        preset_rule("bash", "*", Action::Deny),
        narrow("bash", "*", Action::Ask),
    ];
    let decided = service(
        rules,
        PermissionPresetName::Workspace,
        PermissionPresetLayer::Global,
    );
    for options in option_shapes() {
        assert_eq!(
            decided.decide("bash", "ls", &options).action,
            Action::Deny,
            "{options:?}"
        );
    }
}
/// HIGH: the same through the settings pipeline — the preset layer does not decide alone, so a project `Ask` after a
/// per-preset or global `Deny` cannot relax it, whoever picked the preset and whatever `autoApproveAsk` asks for.
#[test]
fn the_persons_deny_stands_against_a_project_ask() {
    let mut rules: Vec<Rule> = vec![preset_rule("*", "*", Action::Ask)];
    rules.push(rule("bash", "*", Action::Deny));
    rules.push(narrow("bash", "*", Action::Ask));
    let decided = service(
        rules,
        PermissionPresetName::Auto,
        PermissionPresetLayer::Global,
    );
    for options in option_shapes() {
        assert_eq!(
            decided.decide("bash", "ls", &options).action,
            Action::Deny,
            "{options:?}"
        );
    }
}
/// A project `Ask` adds nothing to a person's `Ask`, and a project `Allow` never widens one.
#[test]
fn a_project_ask_never_overrides_a_user_ask() {
    for action in [Action::Ask, Action::Allow] {
        let rules = vec![rule("bash", "*", Action::Ask), narrow("bash", "*", action)];
        let decided = service(
            rules,
            PermissionPresetName::Workspace,
            PermissionPresetLayer::Global,
        );
        assert_eq!(
            decided
                .decide("bash", "ls", &DecisionOptions::default())
                .action,
            Action::Ask,
            "{action:?}"
        );
    }
}
/// The person's CLI rule still decides over an untrusted project's narrow `Deny`.
#[test]
fn a_cli_allow_still_decides_over_a_project_deny() {
    let rules = vec![
        narrow("bash", "*", Action::Deny),
        rule("bash", "*", Action::Allow),
    ];
    let decided = service(
        rules,
        PermissionPresetName::Workspace,
        PermissionPresetLayer::Cli,
    );
    assert_eq!(
        decided
            .decide("bash", "ls", &DecisionOptions::default())
            .action,
        Action::Allow
    );
}
/// MEDIUM: a narrow-only `Allow` never widens anything — not the fail-closed default, not an earlier decision. It is
/// treated as no rule at all, so the decision is the one a ruleset with no matching rule gives.
#[test]
fn a_narrow_allow_never_widens() {
    let alone = vec![narrow("bash", "*", Action::Allow)];
    assert_eq!(
        last_match_narrowed(&alone, last_bash),
        None,
        "a narrow allow is no decision at all"
    );
    let decided = service(
        alone,
        PermissionPresetName::Workspace,
        PermissionPresetLayer::Global,
    );
    for (options, expected) in [
        (DecisionOptions::default(), Action::Ask),
        // `autoApproveAsk` approves the fail-closed default, exactly as with no matching rule.
        (
            DecisionOptions {
                auto_approve_ask: true,
                ..Default::default()
            },
            Action::Allow,
        ),
        (
            DecisionOptions {
                preset_bound: true,
                ..Default::default()
            },
            Action::Ask,
        ),
        (
            DecisionOptions {
                preset_bound: true,
                auto_approve_ask: true,
                ..Default::default()
            },
            Action::Ask,
        ),
    ] {
        assert_eq!(
            decided.decide("bash", "ls", &options).action,
            expected,
            "{options:?}"
        );
    }
    let after_ask = vec![
        rule("bash", "*", Action::Ask),
        narrow("bash", "*", Action::Allow),
    ];
    assert_eq!(
        evaluate_action(&after_ask),
        Action::Ask,
        "a project allow never lifts an earlier ask"
    );
    let after_allow = vec![
        rule("bash", "*", Action::Allow),
        narrow("bash", "*", Action::Allow),
    ];
    assert_eq!(evaluate_action(&after_allow), Action::Allow);
}
fn evaluate_action(rules: &[Rule]) -> Action {
    let decided = last_match_narrowed(rules, last_bash).expect("a match");
    rules[decided].action
}
/// MEDIUM: a plain rule between two narrow runs is never dropped, and the last plain run still wins outright.
#[test]
fn plain_rules_are_never_dropped_between_narrow_runs() {
    let between = vec![
        narrow("bash", "*", Action::Allow),
        rule("bash", "*", Action::Deny),
        narrow("bash", "*", Action::Allow),
        rule("bash", "*", Action::Allow),
    ];
    assert_eq!(
        evaluate_action(&between),
        Action::Allow,
        "the last plain run decides"
    );
    let no_trailing = vec![
        narrow("bash", "*", Action::Allow),
        rule("bash", "*", Action::Deny),
        narrow("bash", "*", Action::Ask),
    ];
    assert_eq!(
        evaluate_action(&no_trailing),
        Action::Deny,
        "the plain deny between the narrow runs is honoured, not hidden"
    );
}
/// Narrow runs apply one after another: each can only tighten the outcome so far.
#[test]
fn narrow_runs_tighten_stepwise() {
    let rules = vec![
        rule("bash", "*", Action::Allow),
        narrow("bash", "*", Action::Ask),
        narrow("bash", "*", Action::Deny),
    ];
    assert_eq!(evaluate_action(&rules), Action::Deny);
    let decided = service(
        rules,
        PermissionPresetName::Workspace,
        PermissionPresetLayer::Global,
    );
    assert_eq!(
        decided
            .decide("bash", "ls", &DecisionOptions::default())
            .action,
        Action::Deny
    );
}
/// MEDIUM: `disabled` reports a tool a project turned off with a tool-wide deny even when the person's rules end with
/// a pattern deny: the two denies are compared as whole-tool decisions, not by action strength alone.
#[test]
fn disabled_sees_a_narrow_tool_wide_deny_under_a_pattern_deny() {
    let rules = vec![
        rule("bash", "*", Action::Allow),
        rule("bash", "rm *", Action::Deny),
        narrow("bash", "*", Action::Deny),
    ];
    assert!(disabled(&["bash".to_string()], &rules).contains("bash"));
    let pattern_only = vec![
        rule("bash", "*", Action::Allow),
        rule("bash", "rm *", Action::Deny),
        narrow("bash", "rm *", Action::Deny),
    ];
    assert!(
        !disabled(&["bash".to_string()], &pattern_only).contains("bash"),
        "a pattern-only deny leaves the tool something to run"
    );
}
/// A narrow run never re-enables a tool a plain tool-wide deny turned off, but a later plain rule still decides.
#[test]
fn a_narrow_allow_does_not_reenable_a_disabled_tool() {
    let kept_off = vec![
        rule("bash", "*", Action::Deny),
        narrow("bash", "*", Action::Allow),
    ];
    assert!(disabled(&["bash".to_string()], &kept_off).contains("bash"));
    // `evaluate` skips a narrow `Allow` and denies every command here, so the tool is off.
    let narrow_deny_then_allow = vec![
        rule("bash", "*", Action::Allow),
        narrow("bash", "*", Action::Deny),
        narrow("bash", "*", Action::Allow),
    ];
    assert_eq!(evaluate_action(&narrow_deny_then_allow), Action::Deny);
    assert!(disabled(&["bash".to_string()], &narrow_deny_then_allow).contains("bash"));
    let re_enabled = vec![
        narrow("bash", "*", Action::Deny),
        rule("bash", "*", Action::Allow),
    ];
    assert!(!disabled(&["bash".to_string()], &re_enabled).contains("bash"));
}
/// What `restrictiveness` ranks, so the comparisons above mean what they say.
#[test]
fn restrictiveness_orders_deny_over_ask_over_allow() {
    assert!(restrictiveness(Action::Deny) > restrictiveness(Action::Ask));
    assert!(restrictiveness(Action::Ask) > restrictiveness(Action::Allow));
}
/// No preset builder produces a narrow-only rule, so the preset layer never depends on the narrowing logic.
#[test]
fn no_preset_rule_is_narrow_only() {
    for preset in [
        PermissionPresetName::Guarded,
        PermissionPresetName::FullAccess,
        PermissionPresetName::Workspace,
        PermissionPresetName::AcceptEdits,
        PermissionPresetName::Auto,
        PermissionPresetName::ReadOnly,
        PermissionPresetName::Ask,
    ] {
        assert!(
            rules_for_preset(preset)
                .iter()
                .all(|rule| rule.preset && !rule.narrow_only),
            "{preset:?}"
        );
    }
}
