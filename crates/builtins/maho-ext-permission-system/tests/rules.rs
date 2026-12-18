use maho_ext_permission_system::{
    cli::*,
    evaluate::evaluate,
    types::{Action, Rule},
    wildcard::matches,
};
fn rule(p: &str, v: &str, a: Action) -> Rule {
    Rule {
        preset: false,
        narrow_only: false,
        permission: p.into(),
        pattern: v.into(),
        action: a,
    }
}
#[test]
fn evaluate_single() {
    let rules = vec![rule("read", "docs/*", Action::Allow)];
    let r = evaluate("read", "docs/guide.md", &[&rules]);
    assert_eq!(r, rule("read", "docs/*", Action::Allow));
}

#[test]
fn evaluate_both() {
    let rules = vec![rule("write", "*.ts", Action::Deny)];
    let r = evaluate("read", "main.ts", &[&rules]);
    assert_eq!(r, rule("read", "*", Action::Ask));
}

#[test]
fn evaluate_last() {
    let rules = vec![
        rule("read", "*", Action::Deny),
        rule("read", "src/*", Action::Allow),
    ];
    let r = evaluate("read", "src/main.ts", &[&rules]);
    assert_eq!(r, rule("read", "src/*", Action::Allow));
}

#[test]
fn evaluate_nomatch() {
    let rules = vec![rule("read", "docs/*", Action::Allow)];
    let r = evaluate("read", "src/main.ts", &[&rules]);
    assert_eq!(r, rule("read", "*", Action::Ask));
}

#[test]
fn evaluate_merged() {
    let defaults = vec![rule("*", "*", Action::Deny)];
    let overrides = vec![rule("read", "src/*", Action::Allow)];
    let r = evaluate("read", "src/main.ts", &[&defaults, &overrides]);
    assert_eq!(r, rule("read", "src/*", Action::Allow));
}

#[test]
fn evaluate_override() {
    let defaults = vec![rule("read", "src/*", Action::Deny)];
    let overrides = vec![rule("read", "src/*", Action::Allow)];
    let r = evaluate("read", "src/main.ts", &[&defaults, &overrides]);
    assert_eq!(r, rule("read", "src/*", Action::Allow));
}

#[test]
fn evaluate_earlier() {
    let defaults = vec![rule("read", "src/*", Action::Allow)];
    let overrides = vec![rule("write", "src/*", Action::Deny)];
    let r = evaluate("read", "src/main.ts", &[&defaults, &overrides]);
    assert_eq!(r, rule("read", "src/*", Action::Allow));
}

#[test]
fn evaluate_three() {
    let defaults = vec![rule("*", "*", Action::Deny)];
    let workspace = vec![rule("read", "src/*", Action::Allow)];
    let session = vec![rule("read", "src/private/*", Action::Ask)];
    let r = evaluate(
        "read",
        "src/private/secret.ts",
        &[&defaults, &workspace, &session],
    );
    assert_eq!(r, rule("read", "src/private/*", Action::Ask));
}

#[test]
fn evaluate_all() {
    let rules = vec![rule("*", "*", Action::Deny)];
    let r = evaluate("bash", "rm -rf /tmp/demo", &[&rules]);
    assert_eq!(r, rule("*", "*", Action::Deny));
}

#[test]
fn evaluate_permission_glob() {
    let rules = vec![rule("*", "src/*", Action::Ask)];
    let r = evaluate("edit", "src/main.ts", &[&rules]);
    assert_eq!(r, rule("*", "src/*", Action::Ask));
}

#[test]
fn evaluate_path_glob() {
    let rules = vec![rule("read", "*", Action::Allow)];
    let r = evaluate("read", "any/path", &[&rules]);
    assert_eq!(r, rule("read", "*", Action::Allow));
}

#[test]
fn evaluate_suffix() {
    let rules = vec![rule("read", "*.env", Action::Ask)];
    let r = evaluate("read", "secret.env", &[&rules]);
    assert_eq!(r, rule("read", "*.env", Action::Ask));
}

#[test]
fn evaluate_specific() {
    let rules = vec![
        rule("read", "*", Action::Deny),
        rule("read", "src/*", Action::Allow),
    ];
    let r = evaluate("read", "src/main.ts", &[&rules]);
    assert_eq!(r, rule("read", "src/*", Action::Allow));
}

#[test]
fn evaluate_late_global() {
    let rules = vec![
        rule("read", "src/*", Action::Allow),
        rule("read", "*", Action::Deny),
    ];
    let r = evaluate("read", "src/main.ts", &[&rules]);
    assert_eq!(r, rule("read", "*", Action::Deny));
}

#[test]
fn evaluate_empty() {
    let r = evaluate("read", "docs/readme.md", &[]);
    assert_eq!(r, rule("read", "*", Action::Ask));
}

#[test]
fn evaluate_wrong_permission() {
    let rules = vec![rule("write", "docs/*", Action::Deny)];
    let r = evaluate("read", "docs/readme.md", &[&rules]);
    assert_eq!(r, rule("read", "*", Action::Ask));
}

#[test]
fn evaluate_wrong_path() {
    let rules = vec![rule("read", "src/*", Action::Allow)];
    let r = evaluate("read", "docs/readme.md", &[&rules]);
    assert_eq!(r, rule("read", "*", Action::Ask));
}

#[test]
fn wildcard_exact() {
    assert!(matches("read", "read"));
    assert!(!matches("read", "write"));
}
#[test]
fn wildcard_star() {
    assert!(matches("anthropic-web-search", "anthropic-*"));
    assert!(matches("read", "*"));
    assert!(matches("", "*"));
}
#[test]
fn wildcard_question() {
    assert!(matches("read", "rea?"));
    assert!(matches("read", "re??"));
    assert!(!matches("read", "re???"));
}
#[test]
fn wildcard_backtrack() {
    assert!(matches("hello-world-test", "hello*test"));
    assert!(!matches("hello-world-test", "hello?foo*"));
}
#[test]
fn cli_simple() {
    let r = parse_permission_flag("bash=allow");
    assert_eq!(r.len(), 1);
}

#[test]
fn cli_multiple() {
    let r = parse_permission_flag("bash=allow,edit=deny");
    assert_eq!(r.len(), 2);
}

#[test]
fn cli_pattern() {
    let r = parse_permission_flag("bash:git *=allow");
    assert_eq!(r.len(), 1);
}

#[test]
fn cli_wildcard() {
    let r = parse_permission_flag("*=allow");
    assert_eq!(r.len(), 1);
}

#[test]
fn cli_mixed() {
    let r = parse_permission_flag("bash=allow,edit:src/*=deny,write=ask");
    assert_eq!(r.len(), 3);
}

#[test]
fn cli_whitespace() {
    let r = parse_permission_flag("bash = allow , edit = deny");
    assert_eq!(r.len(), 2);
}

#[test]
fn cli_empty() {
    let r = parse_permission_flag("");
    assert_eq!(r.len(), 0);
}

#[test]
fn cli_invalid() {
    let r = parse_permission_flag("bash=allow,invalid,edit=deny");
    assert_eq!(r.len(), 2);
}

#[test]
fn cli_actions() {
    let r = parse_permission_flag("bash=allow,edit=deny,write=ask");
    assert_eq!(r.len(), 3);
}

#[test]
fn cli_spaces() {
    let r = parse_permission_flag("bash:rm -rf *=deny");
    assert_eq!(r.len(), 1);
}
#[test]
fn preset_names() {
    for v in ["full-access", "workspace", "read-only", "ask"] {
        assert!(parse_permission_preset_flag(v).is_some());
    }
}
#[test]
fn preset_trim() {
    assert_eq!(
        parse_permission_preset_flag(" workspace "),
        parse_permission_preset_flag("workspace")
    );
}
#[test]
fn preset_invalid() {
    assert!(parse_permission_preset_flag("dangerous").is_none());
}

/// MEDIUM: `Rule` round-trips through serde without lifting an untrusted project's narrowing, while `preset`
/// keeps failing closed (a serialized `preset: true` must not come back as a preset rule).
#[test]
fn narrow_only_round_trips_and_preset_still_fails_closed() {
    let narrow = Rule {
        narrow_only: true,
        ..rule("bash", "*", Action::Ask)
    };
    let preset = Rule {
        preset: true,
        ..rule("bash", "*", Action::Deny)
    };
    let text = serde_json::to_string(&vec![narrow.clone(), preset]).expect("serialize");
    assert!(text.contains("\"narrow_only\":true"), "{text}");
    let back: Vec<Rule> = serde_json::from_str(&text).expect("deserialize");
    assert_eq!(back[0], narrow, "the narrowing survived the round trip");
    assert!(
        !back[1].preset,
        "`preset` still does not survive it, so a rule never becomes a preset rule"
    );
}
