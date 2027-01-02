use maho_ext_permission_system::{
    cli::parse_permission_preset_name,
    config::{PresetContext, rules_for_preset_in},
    evaluate::evaluate,
    events::PermissionEventEmitter,
    external_dir::{extract_external_paths, is_credential_path},
    non_interactive::handle_no_ui,
    parsers::{ShellKind, create_builtin_parser_registry_in},
    service::{DecisionOptions, PermissionService},
    types::*,
};
use std::path::Path;

fn context() -> PresetContext {
    PresetContext {
        agent_dir: "/home/u/.mhc/agent".into(),
        temp_dir: "/tmp".into(),
    }
}
fn guarded() -> Ruleset {
    rules_for_preset_in(PermissionPresetName::Guarded, &context())
}
fn request(permission: &str, pattern: &str) -> Request {
    Request {
        id: "g-1".into(),
        session_id: "s".into(),
        permission: permission.into(),
        patterns: vec![pattern.into()],
        always: vec![],
        original_paths: None,
        metadata: Default::default(),
        wider_always: None,
        tool: None,
    }
}

#[test]
fn guarded_parses_and_round_trips_through_serde_for_handover() {
    assert_eq!(
        parse_permission_preset_name("guarded"),
        Some(PermissionPresetName::Guarded)
    );
    assert_eq!(
        serde_json::to_value(PermissionPresetName::Guarded).expect("json"),
        serde_json::json!("guarded")
    );
    let back: PermissionPresetName =
        serde_json::from_value(serde_json::json!("guarded")).expect("parse");
    assert_eq!(back, PermissionPresetName::Guarded);
}

#[test]
fn guarded_allows_mhc_owned_paths_and_asks_for_credentials_and_system_temp() {
    let rules = guarded();
    assert_eq!(
        evaluate(
            "external_directory",
            "/home/u/.mhc/agent/sessions/*",
            &[&rules]
        )
        .action,
        Action::Allow
    );
    assert_eq!(
        evaluate("external_directory", "/home/u/.mhc/memory/*", &[&rules]).action,
        Action::Allow
    );
    assert_eq!(
        evaluate("external_directory", "/home/u/.mhc/agent/*", &[&rules]).action,
        Action::Ask
    );
    assert_eq!(
        evaluate("credential_file", "/home/u/.mhc/agent/auth.json", &[&rules]).action,
        Action::Ask
    );
    assert_eq!(
        evaluate("external_directory", "/tmp/*", &[&rules]).action,
        Action::Ask
    );
}

#[test]
fn credential_files_are_detected_even_when_cwd_is_the_agent_dir() {
    let agent = Path::new("/home/u/.mhc/agent");
    let home = Path::new("/home/u");
    assert!(is_credential_path("auth.json", agent, home, agent));
    assert!(is_credential_path("./auth.json.lock", agent, home, agent));
    let parsers = create_builtin_parser_registry_in(agent, ShellKind::Bash);
    for name in [
        "legacy-credentials.json",
        ".legacy-credentials-moving.json",
        "oauth.json",
        "oauth.json.migrated",
        "oauth.json.migrated.12",
    ] {
        assert!(is_credential_path(name, agent, home, agent), "{name}");
        let requests = parsers.parse(
            "bash",
            &serde_json::json!({ "command": format!("cat {name}") }),
            (agent, home),
        );
        assert!(
            requests
                .iter()
                .any(|request| request.permission == "credential_file"),
            "{name}"
        );
    }
    assert!(!is_credential_path(
        "oauth.json.migrated.txt",
        agent,
        home,
        agent
    ));
    assert!(is_credential_path(
        "/home/u/.mhc/agent/auth.json",
        Path::new("/work"),
        home,
        agent
    ));
    assert!(!is_credential_path("settings.json", agent, home, agent));
    assert!(!is_credential_path(
        "auth.json",
        Path::new("/work"),
        home,
        agent
    ));
    // Headless: the credential request is asked, so it is refused, not silently allowed.
    assert_eq!(
        evaluate(
            "credential_file",
            "/home/u/.mhc/agent/auth.json",
            &[&guarded()]
        )
        .action,
        Action::Ask
    );
    let outcome = handle_no_ui(
        &request("credential_file", "auth.json"),
        false,
        &PermissionEventEmitter::default(),
    )
    .expect("emit");
    assert_eq!(outcome.reply, Reply::Reject);
}

#[test]
fn headless_external_access_is_rejected_with_actionable_message() {
    let outcome = handle_no_ui(
        &request("external_directory", "/etc/passwd"),
        false,
        &PermissionEventEmitter::default(),
    )
    .expect("emit");
    assert_eq!(
        outcome.refusal.as_deref(),
        Some(
            format!("Permission required to access /etc/passwd outside the working directory. Allow it with --permission external_directory=allow, set permissionPreset to \"full-access\", or add a permission rule. {DENIAL_IS_FINAL}").as_str()
        )
    );
    // The refusal still tells the model not to reach the refused result another way.
    assert!(
        outcome
            .refusal
            .is_some_and(|refusal| refusal.contains(NO_OTHER_ROUTE))
    );
}

#[test]
fn headless_cli_override_allows_external_access() {
    // The CLI override is merged into the session rules, so the service never asks and no-UI is not reached.
    let mut rules = guarded();
    rules.push(Rule {
        preset: false,
        narrow_only: false,
        permission: "external_directory".into(),
        pattern: "*".into(),
        action: Action::Allow,
    });
    assert_eq!(
        evaluate("external_directory", "/etc/passwd", &[&rules]).action,
        Action::Allow
    );
}

#[test]
fn read_of_auth_json_with_cwd_equal_to_agent_dir_is_refused_headlessly_through_the_registry() {
    let agent = tempfile::tempdir().expect("agent dir");
    let home = Path::new("/home/u");
    let registry = create_builtin_parser_registry_in(agent.path(), ShellKind::Bash);
    let requests = registry.parse(
        "read",
        &serde_json::json!({ "path": "auth.json" }),
        (agent.path(), home),
    );
    let credential = requests
        .iter()
        .find(|request| request.permission == "credential_file")
        .expect("credential_file request for auth.json");
    let rules = rules_for_preset_in(
        PermissionPresetName::Guarded,
        &PresetContext {
            agent_dir: agent.path().into(),
            temp_dir: "/tmp".into(),
        },
    );
    assert_eq!(
        evaluate("credential_file", &credential.patterns[0], &[&rules]).action,
        Action::Ask
    );
    let outcome = handle_no_ui(
        &request("credential_file", &credential.patterns[0]),
        false,
        &PermissionEventEmitter::default(),
    )
    .expect("emit");
    assert_eq!(outcome.reply, Reply::Reject);
    // The same file is not a credential under a different session agent dir.
    let other = tempfile::tempdir().expect("other dir");
    let registry = create_builtin_parser_registry_in(other.path(), ShellKind::Bash);
    assert!(
        registry
            .parse(
                "read",
                &serde_json::json!({ "path": "auth.json" }),
                (agent.path(), home)
            )
            .iter()
            .all(|request| request.permission != "credential_file")
    );
}

#[cfg(unix)]
#[test]
fn a_path_in_a_variable_or_a_script_text_is_detected_and_a_computed_one_is_not() {
    // IS-1 best-effort statement: what a command names is inspected, not what a program computes while it runs.
    let cwd = Path::new("/workspace/project");
    let home = Path::new("/home/u");
    for command in ["FOO=/etc/x cat $FOO", "python -c 'open(\"/etc/x\")'"] {
        assert_eq!(
            extract_external_paths(command, cwd, home),
            vec!["/etc/x"],
            "{command}"
        );
    }
    assert!(extract_external_paths("python -c 'open(chr(47) + \"etc\")'", cwd, home).is_empty());
    assert_eq!(
        extract_external_paths("cat /etc/passwd", cwd, home),
        vec!["/etc/passwd"]
    );
}

#[test]
fn a_command_after_a_shell_separator_keeps_its_external_operands() {
    let cwd = Path::new("/workspace/project");
    let home = Path::new("/home/u");
    let mut hidden = Vec::new();
    for (command, expected) in [
        ("a;b /outside/x", vec!["/outside/x"]),
        ("x;cat</outside/secret", vec!["/outside/secret"]),
        (
            "echo it\\'s https://x;cat</outside/secret",
            vec!["/outside/secret"],
        ),
        ("true&&cat /outside/x", vec!["/outside/x"]),
        ("false||cat /outside/x", vec!["/outside/x"]),
        ("ls|cat /outside/x", vec!["/outside/x"]),
        ("sleep 1&cat /outside/x", vec!["/outside/x"]),
        (
            "cd /workspace/project;/outside/bin/tool arg",
            vec!["/outside/bin/tool"],
        ),
        ("cd src\n/outside/bin/tool arg", vec!["/outside/bin/tool"]),
    ] {
        let found = extract_external_paths(command, cwd, home);
        if found != expected {
            hidden.push(format!(
                "{command:?}: expected {expected:?}, found {found:?}"
            ));
        }
    }
    assert!(
        hidden.is_empty(),
        "operands hidden by a shell separator:\n{}",
        hidden.join("\n")
    );
}

#[test]
fn a_redirection_target_is_an_operand_wherever_it_is_written() {
    let cwd = Path::new("/workspace/project");
    let home = Path::new("/home/u");
    let mut hidden = Vec::new();
    for (command, expected) in [
        ("cat</outside/secret", vec!["/outside/secret"]),
        ("cat </outside/secret", vec!["/outside/secret"]),
        ("echo hi>/outside/x", vec!["/outside/x"]),
        ("echo hi >>/outside/x", vec!["/outside/x"]),
        ("cat<<</outside/x", vec!["/outside/x"]),
        ("echo hi 2>/outside/x", vec!["/outside/x"]),
        ("echo hi &>/outside/x", vec!["/outside/x"]),
        ("a&&cat>/outside/x", vec!["/outside/x"]),
        ("echo hi>../escaped", vec!["../escaped"]),
        ("cmd 2>&1", vec![]),
    ] {
        let found = extract_external_paths(command, cwd, home);
        if found != expected {
            hidden.push(format!(
                "{command:?}: expected {expected:?}, found {found:?}"
            ));
        }
    }
    assert!(
        hidden.is_empty(),
        "redirection targets hidden from the guard:\n{}",
        hidden.join("\n")
    );
}

#[test]
fn quoted_and_escaped_operators_do_not_end_a_word() {
    let cwd = Path::new("/workspace/project");
    let home = Path::new("/home/u");
    for command in [
        "echo 'x;cat</outside/secret'",
        "echo \"x;/outside/y\"",
        "echo \"a>/outside/x\"",
        "echo x\\;cat\\</outside/secret",
    ] {
        assert!(
            extract_external_paths(command, cwd, home).is_empty(),
            "{command}"
        );
    }
}

#[cfg(unix)]
#[test]
fn the_bash_parser_requests_the_operands_behind_shell_operators() {
    let agent = tempfile::tempdir().expect("agent dir");
    let registry = create_builtin_parser_registry_in(agent.path(), ShellKind::Bash);
    let location = (Path::new("/workspace/project"), Path::new("/home/u"));
    for command in [
        "x;cat</outside/secret",
        "cat</outside/secret",
        "a&&cat>/outside/secret",
    ] {
        let requests = registry.parse("bash", &serde_json::json!({ "command": command }), location);
        let external = requests
            .iter()
            .find(|request| request.permission == "external_directory");
        assert_eq!(
            external.map(|request| request.patterns.clone()),
            Some(vec!["/outside/secret".to_string()]),
            "{command}"
        );
    }
    let credential = format!("true;cat<{}", agent.path().join("auth.json").display());
    let requests = registry.parse(
        "bash",
        &serde_json::json!({ "command": credential.as_str() }),
        location,
    );
    assert!(
        requests
            .iter()
            .any(|request| request.permission == "credential_file"),
        "{credential}"
    );
}

#[test]
fn a_credential_file_is_protected_under_its_other_names() {
    let root = tempfile::tempdir().expect("root");
    let agent = root.path().join("agent");
    let project = root.path().join("project");
    std::fs::create_dir(&agent).expect("agent");
    std::fs::create_dir(&project).expect("project");
    std::fs::write(agent.join("auth.json"), "{}").expect("auth");
    std::fs::write(agent.join("settings.json"), "{}").expect("settings");
    std::fs::hard_link(agent.join("auth.json"), project.join("notes.txt")).expect("hard link");
    std::fs::write(agent.join("oauth.json.migrated.1"), "{}").expect("archive");
    std::fs::hard_link(
        agent.join("oauth.json.migrated.1"),
        project.join("archive.txt"),
    )
    .expect("archive hard link");
    let home = Path::new("/home/u");
    let protected = |path: &str| is_credential_path(path, &project, home, &agent);
    assert!(protected("notes.txt"));
    assert!(protected("archive.txt"));
    assert!(!protected("../agent/settings.json"));
    // Another case is the same file only where the volume says so.
    assert_eq!(
        protected("../agent/AUTH.JSON"),
        agent.join("AUTH.JSON").exists()
    );
    // The bare name in a command is looked at in any case too.
    let requests = create_builtin_parser_registry_in(&agent, ShellKind::Bash).parse(
        "bash",
        &serde_json::json!({ "command": "cat AUTH.JSON" }),
        (&agent, home),
    );
    assert_eq!(
        requests
            .iter()
            .any(|request| request.permission == "credential_file"),
        agent.join("AUTH.JSON").exists()
    );
}

/// A rule on a credential file names that file, whatever spelling a call or a command uses for it.
#[test]
fn a_credential_rule_is_decided_by_the_file_a_call_opens() {
    let root = tempfile::tempdir().expect("root");
    let (project, agent) = (root.path().join("project"), root.path().join("agent"));
    std::fs::create_dir(&project).expect("project");
    std::fs::create_dir(&agent).expect("agent");
    std::fs::write(agent.join("auth.json"), "{}").expect("auth");
    let rule = |pattern: &str, action| Rule {
        preset: false,
        narrow_only: false,
        permission: "credential_file".into(),
        pattern: pattern.into(),
        action,
    };
    let denied = agent.join("auth.json").display().to_string();
    let service = PermissionService::new(
        vec![rule("*", Action::Allow), rule(&denied, Action::Deny)],
        Vec::new(),
        PermissionEventEmitter::default(),
    );
    let registry = create_builtin_parser_registry_in(&agent, ShellKind::Bash);
    for (tool, input) in [
        ("read", serde_json::json!({ "path": "../agent/auth.json" })),
        ("write", serde_json::json!({ "path": "../agent/auth.json" })),
        (
            "monitor",
            serde_json::json!({ "path": "../agent/auth.json" }),
        ),
        (
            "bash",
            serde_json::json!({ "command": "cat ../agent/auth.json" }),
        ),
    ] {
        let request = registry
            .parse(tool, &input, (&project, Path::new("/home/u")))
            .into_iter()
            .find(|request| request.permission == "credential_file")
            .unwrap_or_else(|| panic!("{tool}: no credential_file request"));
        let options = DecisionOptions {
            executed: request.executed.clone(),
            ..DecisionOptions::default()
        };
        assert_eq!(
            service
                .decide("credential_file", &request.patterns[0], &options)
                .action,
            Action::Deny,
            "{tool}"
        );
    }
}

/// The lock file does not exist yet, so only its name can be compared.
#[cfg(any(windows, target_os = "macos"))]
#[test]
fn a_missing_credential_file_is_protected_in_another_case() {
    let agent = tempfile::tempdir().expect("agent");
    let home = Path::new("/home/u");
    assert!(is_credential_path(
        "AUTH.JSON.LOCK",
        agent.path(),
        home,
        agent.path()
    ));
}

#[cfg(windows)]
#[test]
fn a_credential_file_is_protected_behind_a_windows_name_ending() {
    let agent = tempfile::tempdir().expect("agent");
    std::fs::write(agent.path().join("auth.json"), "{}").expect("auth");
    let home = Path::new(r"C:\Users\u");
    for name in ["auth.json.", "auth.json ", "auth.json::$DATA"] {
        assert!(
            is_credential_path(name, agent.path(), home, agent.path()),
            "{name:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_credential_file_that_does_not_exist_yet_is_known_by_where_it_would_be() {
    let root = tempfile::tempdir().expect("root");
    let (project, agent) = (root.path().join("project"), root.path().join("agent"));
    std::fs::create_dir(&project).expect("project");
    std::fs::create_dir(&agent).expect("agent");
    std::os::unix::fs::symlink(&agent, project.join("link")).expect("link");
    let credential = |path: &str| is_credential_path(path, &project, root.path(), &agent);
    assert!(credential("link/auth.json"));
    assert!(credential("../agent/auth.json.lock"));
    // A project's own file of that name is not one of them.
    assert!(!credential("auth.json"));
    std::fs::write(project.join("auth.json"), "{}").expect("file");
    assert!(!credential("auth.json"));
}
