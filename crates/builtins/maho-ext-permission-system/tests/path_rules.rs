//! senpi#4391: a path rule decides by the file a call opens, whatever spelling the call used.
use maho_ext_gpt_apply_patch::workspace::resolve_patch_path;
use maho_ext_permission_system::{
    events::PermissionEventEmitter,
    parsers::create_builtin_parser_registry,
    service::{DecisionOptions, PermissionService},
    types::{Action, Rule},
};
use maho_tools::path_utils::{expand_path, resolve_to_cwd};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn rule(permission: &str, pattern: &str, action: Action) -> Rule {
    Rule {
        preset: false,
        narrow_only: false,
        permission: permission.into(),
        pattern: pattern.into(),
        action,
    }
}

/// A project with `secret/key` and `docs/guide`.
fn project() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().expect("root");
    let project = root.path().join("project");
    for (folder, file) in [("secret", "key"), ("docs", "guide")] {
        std::fs::create_dir_all(project.join(folder)).expect("folder");
        std::fs::write(project.join(folder).join(file), "x").expect("file");
    }
    (root, project)
}

/// The strictest decision over every request one call makes.
fn decide(rules: &[Rule], approved: &[Rule], cwd: &Path, tool: &str, input: &Value) -> Action {
    decide_at(rules, approved, (cwd, Path::new("/home/u")), tool, input)
}

/// [`decide`] for a call made in `location`, the working directory and the home directory.
fn decide_at(
    rules: &[Rule],
    approved: &[Rule],
    location: (&Path, &Path),
    tool: &str,
    input: &Value,
) -> Action {
    let service = PermissionService::new(
        rules.to_vec(),
        approved.to_vec(),
        PermissionEventEmitter::default(),
    );
    let mut action = Action::Allow;
    for request in create_builtin_parser_registry().parse(tool, input, location) {
        let options = DecisionOptions {
            rule_aliases: request.rule_aliases.clone(),
            original_paths: request.original_paths.clone(),
            executed: request.executed.clone(),
            ..DecisionOptions::default()
        };
        for pattern in &request.patterns {
            match service
                .decide(&request.permission, pattern, &options)
                .action
            {
                Action::Deny => return Action::Deny,
                Action::Ask => action = Action::Ask,
                Action::Allow => {}
            }
        }
    }
    action
}

fn input_with(tool: &str, path: &str) -> Value {
    match tool {
        "apply_patch" => {
            json!({ "input": format!("*** Begin Patch\n*** Add File: {path}\n+x\n*** End Patch") })
        }
        "look_at" => json!({ "file_path": path, "goal": "x" }),
        "lsp_diagnostics" => json!({ "filePath": path }),
        _ => json!({ "path": path, "pattern": "x" }),
    }
}

fn with_path(rules: &[Rule], cwd: &Path, tool: &str, path: &str) -> Action {
    decide(rules, &[], cwd, tool, &input_with(tool, path))
}

/// The last two have no parser of ours.
const PATH_TOOLS: [&str; 12] = [
    "read",
    "write",
    "edit",
    "multiedit",
    "apply_patch",
    "grep",
    "ls",
    "find",
    "glob",
    "monitor",
    "look_at",
    "lsp_diagnostics",
];

fn denied_secret() -> [Rule; 2] {
    [
        rule("*", "*", Action::Allow),
        rule("*", "secret/**", Action::Deny),
    ]
}

#[test]
fn a_denied_folder_is_denied_in_every_spelling() {
    let (_root, project) = project();
    let absolute = project.join("secret").join("key").display().to_string();
    for tool in PATH_TOOLS {
        for path in [
            "secret/key",
            "./secret/key",
            "docs/../secret/key",
            "secret/not-there-yet",
            "./secret/new/not-there-yet",
            absolute.as_str(),
        ] {
            assert_eq!(
                with_path(&denied_secret(), &project, tool, path),
                Action::Deny,
                "{tool} {path}"
            );
        }
        for path in ["docs/guide", "./docs/guide", "secret-not"] {
            assert_eq!(
                with_path(&denied_secret(), &project, tool, path),
                Action::Allow,
                "{tool} {path}"
            );
        }
    }
}

/// The rules judge what the tool opens, read from the folder of the session. On Windows `/x` and `\x` are on the drive
/// of that folder, whatever drive this process is on.
#[test]
fn a_path_is_judged_where_its_tool_opens_it() {
    // This process runs elsewhere, and nothing has to be there.
    let project = Path::new(if cfg!(windows) {
        r"Q:\mhc-absent\project"
    } else {
        "/mhc-absent/project"
    });
    for tool in PATH_TOOLS {
        for raw in ["secret/key", "/secret/key", r"\secret\key"] {
            let opened = match tool {
                "apply_patch" => resolve_patch_path(project, Path::new(raw)),
                "monitor" => project.join(expand_path(raw, project)),
                _ => resolve_to_cwd(raw, project),
            };
            if cfg!(windows) {
                assert!(opened.starts_with(r"Q:\"), "{tool} {raw}: {opened:?}");
            }
            let judged: Vec<PathBuf> = create_builtin_parser_registry()
                .parse(
                    tool,
                    &input_with(tool, raw),
                    (project, Path::new("/home/u")),
                )
                .into_iter()
                .filter_map(|request| request.executed)
                .flat_map(|executed| executed.opened)
                .map(|(_, path)| path)
                .collect();
            assert!(
                !judged.is_empty() && judged.iter().all(|path| *path == opened),
                "{tool} {raw} opens {opened:?}, judged {judged:?}"
            );
        }
    }
}

/// `apply_patch` expands `~` and, on Windows, a Unix shell's drive spelling: the rules judge the file it writes.
#[test]
fn a_patch_path_in_a_shell_spelling_is_judged_where_it_is_written() {
    let project = Path::new(if cfg!(windows) {
        r"Q:\mhc-absent\project"
    } else {
        "/mhc-absent/project"
    });
    for raw in [
        "~/.ssh/config",
        "~/../elsewhere/x",
        "/c/work/x",
        "/mnt/d/work/x",
        "/tmp/x",
    ] {
        let written = resolve_patch_path(project, Path::new(raw));
        assert!(
            !written.starts_with(project),
            "{raw} leaves the project: {written:?}"
        );
        let judged: Vec<PathBuf> = create_builtin_parser_registry()
            .parse(
                "apply_patch",
                &input_with("apply_patch", raw),
                (project, Path::new("/home/u")),
            )
            .into_iter()
            .filter_map(|request| request.executed)
            .flat_map(|executed| executed.opened)
            .map(|(_, path)| path)
            .collect();
        // The edit and the folder outside the project are asked about apart, both for the written file.
        assert!(
            !judged.is_empty() && judged.iter().all(|path| *path == written),
            "{raw} writes {written:?}, judged {judged:?}"
        );
    }
}

/// `path` without its drive: `\x` for `C:\x`.
#[cfg(windows)]
fn without_drive(path: &Path) -> String {
    let rooted: PathBuf = path.components().skip(1).collect();
    rooted.display().to_string()
}

/// The temporary folder of a CI runner and its checkout are on two drives, so this process is not on the session's.
#[cfg(windows)]
#[test]
fn a_path_and_a_rule_without_a_drive_are_on_the_drive_of_the_session() {
    let (_root, project) = project();
    let secret = project.join("secret");
    let bare = without_drive(&secret);
    let spellings = [secret.display().to_string(), bare.replace('\\', "/"), bare];
    for folder in &spellings {
        let rules = [
            rule("*", "*", Action::Allow),
            rule("*", &format!("{folder}/*"), Action::Deny),
        ];
        for tool in PATH_TOOLS {
            for written in &spellings {
                assert_eq!(
                    with_path(&rules, &project, tool, &format!("{written}/key")),
                    Action::Deny,
                    "{tool} {written} beside a rule on {folder}"
                );
            }
            assert_eq!(
                with_path(&rules, &project, tool, "docs/guide"),
                Action::Allow,
                "{tool} beside a rule on {folder}"
            );
        }
    }
}

/// A request of a tool's own parser names no opened file. Its paths are still read in the folder of the session, not in
/// the one, or on the drive, this process runs in.
#[test]
fn a_request_without_an_opened_file_is_read_in_the_folder_of_the_session() {
    let (root, project) = project();
    let outside = root.path().join("outside");
    std::fs::create_dir(&outside).expect("outside");
    let service = PermissionService::new(
        vec![
            rule("*", "*", Action::Allow),
            rule(
                "external_directory",
                &format!("{}/*", outside.display()),
                Action::Deny,
            ),
        ],
        Vec::new(),
        PermissionEventEmitter::default(),
    )
    .with_store_paths(&root.path().join("agent"), &project);
    let decided = |path: &str| {
        service
            .decide("external_directory", path, &DecisionOptions::default())
            .action
    };
    assert_eq!(decided("../outside/key"), Action::Deny);
    assert_eq!(decided("../other/key"), Action::Allow);
}

#[test]
fn an_absolute_rule_covers_a_relative_path() {
    let (_root, project) = project();
    let rules = [
        rule("*", "*", Action::Allow),
        // The separators of a rule built from the home directory are mixed on Windows.
        rule(
            "*",
            &format!("{}/secret/*", project.display()),
            Action::Deny,
        ),
    ];
    for tool in PATH_TOOLS {
        assert_eq!(
            with_path(&rules, &project, tool, "secret/key"),
            Action::Deny,
            "{tool}"
        );
    }
}

#[test]
fn another_case_is_the_same_folder_only_where_the_volume_says_so() {
    let (_root, project) = project();
    let expected = if project.join("SECRET").exists() {
        Action::Deny
    } else {
        Action::Allow
    };
    for path in ["SECRET/key", "Secret/not-there-yet"] {
        assert_eq!(
            with_path(&denied_secret(), &project, "write", path),
            expected,
            "{path}"
        );
    }
}

#[cfg(windows)]
#[test]
fn a_denied_file_is_denied_behind_a_windows_name_ending() {
    let (_root, project) = project();
    let rules = [
        rule("*", "*", Action::Allow),
        rule("read", "secret/key", Action::Deny),
    ];
    for path in [
        r"secret\key",
        "secret/key.",
        "secret/key ",
        "secret/key::$DATA",
        "secret./key",
    ] {
        assert_eq!(
            with_path(&rules, &project, "read", path),
            Action::Deny,
            "{path:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_denied_folder_stays_denied_through_a_link() {
    use std::os::unix::fs::symlink;
    let (_root, project) = project();
    symlink("secret", project.join("link")).expect("link");
    symlink("secret/new", project.join("dangling")).expect("dangling link");
    for tool in PATH_TOOLS {
        for path in ["link/key", "link/not-there-yet", "dangling"] {
            assert_eq!(
                with_path(&denied_secret(), &project, tool, path),
                Action::Deny,
                "{tool} {path}"
            );
        }
        // A rule written through the link means the same folder.
        let rules = [
            rule("*", "*", Action::Allow),
            rule("*", "link/*", Action::Deny),
        ];
        assert_eq!(
            with_path(&rules, &project, tool, "secret/key"),
            Action::Deny,
            "{tool}"
        );
    }
}

/// The system applies `..` to the folder a link leads to; the write tool folds it in the text before it opens the file.
#[cfg(unix)]
#[test]
fn a_parent_step_after_a_link_is_read_the_way_the_tool_opens_it() {
    let (_root, project) = project();
    std::fs::create_dir(project.join("secret/sub")).expect("folder");
    std::os::unix::fs::symlink("secret/sub", project.join("link")).expect("link");
    // multiedit has no tool of ours, so both readings count.
    for (tool, expected) in [
        ("monitor", Action::Deny),
        ("multiedit", Action::Deny),
        ("write", Action::Allow),
    ] {
        assert_eq!(
            with_path(&denied_secret(), &project, tool, "link/../key"),
            expected,
            "{tool}"
        );
    }
}

/// Such a tool may read `~` as the home directory or, like look_at, as a name in the project, so both are judged.
#[cfg(unix)]
#[test]
fn a_tool_without_a_parser_is_judged_on_every_reading_of_a_home_path() {
    let (_root, project) = project();
    let home = PathBuf::from(std::env::var_os("HOME").expect("home"));
    let decided = |rules: &[Rule], approved: &[Rule], path: &str| {
        let input = input_with("look_at", path);
        decide_at(rules, approved, (&project, &home), "look_at", &input)
    };
    let mut rules = denied_secret().to_vec();
    let private = home.join("mhc-absent/*").display().to_string();
    rules.push(rule("*", &private, Action::Deny));
    assert_eq!(decided(&rules, &[], "~/mhc-absent/key"), Action::Deny);
    assert_eq!(decided(&rules, &[], "~/mhc-other/key"), Action::Allow);
    std::os::unix::fs::symlink("secret", project.join("~")).expect("link");
    assert_eq!(decided(&rules, &[], "~/mhc-other/key"), Action::Deny);
    // "Allow always" remembers the home directory only: the file the project's `~` link leads to is asked about.
    let remembered: Vec<Rule> = create_builtin_parser_registry()
        .parse(
            "look_at",
            &input_with("look_at", "~/key"),
            (&project, &home),
        )
        .into_iter()
        .flat_map(|request| request.always)
        .map(|pattern| rule("look_at", &pattern, Action::Allow))
        .collect();
    let ask = [rule("*", "*", Action::Ask)];
    assert_eq!(decided(&ask, &[], "~/key"), Action::Ask);
    assert_eq!(decided(&ask, &remembered, "~/key"), Action::Ask);
    assert_eq!(decided(&ask, &remembered, "secret/key"), Action::Ask);
}

/// Links named like the home spellings must not lead the tool to another file than the one the rules judged.
#[cfg(unix)]
#[tokio::test]
async fn monitor_opens_the_file_the_rules_decide_on() {
    use maho_ext_terminal::{
        manager::TerminalManager, monitor_registry::MonitorRegistry,
        terminal_manifest_model::FileEvent, tools::monitor::execute_monitor,
    };
    let (_root, project) = project();
    std::fs::create_dir(project.join("secret/sub")).expect("folder");
    for (target, link) in [("secret", "~"), ("secret", "$HOME"), ("secret/sub", "link")] {
        std::os::unix::fs::symlink(target, project.join(link)).expect("link");
    }
    let mut manager = TerminalManager::default();
    let mut registry = MonitorRegistry::new(|_| {});
    for path in [
        "docs/guide",
        "@docs/guide",
        "~/key",
        "$HOME/key",
        "link/../key",
    ] {
        let input = json!({ "description": "watch", "path": path, "event": "modify" });
        let location = (project.as_path(), Path::new("/home/u"));
        let judged = create_builtin_parser_registry()
            .parse("monitor", &input, location)
            .into_iter()
            .find_map(|request| request.executed)
            .expect("the file the rules decide on");
        let started = execute_monitor(&mut manager, &mut registry, &input, &project, None);
        let details = started.details.expect("a started watch");
        let watched = details["bash_id"].as_str().expect("id");
        let (expected, _) = registry
            .register_file("judged", &judged.opened[0].1, FileEvent::Modify, 60_000)
            .expect("judged watch");
        let (watched, expected) = (
            registry.file_checkpoint(watched).expect("checkpoint"),
            registry.file_checkpoint(&expected).expect("checkpoint"),
        );
        assert_eq!(watched, expected, "{path}");
    }
    registry.dispose();
    let decided = |path| with_path(&denied_secret(), &project, "monitor", path);
    assert_eq!(decided("$HOME/key"), Action::Deny);
    assert_eq!(decided("~/key"), Action::Allow);
}

#[cfg(unix)]
#[test]
fn a_path_that_cannot_be_resolved_is_refused_beside_a_deny_rule_and_never_allowed() {
    use std::os::unix::fs::symlink;
    let (_root, project) = project();
    symlink("b", project.join("a")).expect("link");
    symlink("a", project.join("b")).expect("link");
    assert_eq!(
        with_path(&denied_secret(), &project, "write", "a/key"),
        Action::Deny
    );
    let without_deny = [
        rule("*", "*", Action::Allow),
        rule("edit", "docs/*", Action::Ask),
    ];
    assert_eq!(
        with_path(&without_deny, &project, "write", "a/key"),
        Action::Ask
    );
    // A blanket rule needs no file to decide.
    let blanket = [rule("*", "*", Action::Allow)];
    assert_eq!(
        with_path(&blanket, &project, "write", "a/key"),
        Action::Allow
    );
}

#[test]
fn an_allowed_folder_grants_nothing_outside_it() {
    let (_root, project) = project();
    let rules = [
        rule("*", "*", Action::Ask),
        rule("edit", "secret/**", Action::Deny),
        rule("edit", "docs/**", Action::Allow),
        rule("grep", "docs/**", Action::Allow),
    ];
    for (path, expected) in [
        ("docs/guide", Action::Allow),
        ("./docs/guide", Action::Allow),
        ("secret/../docs/guide", Action::Allow),
        ("docs/../secret/key", Action::Deny),
        ("docs/../notes", Action::Ask),
    ] {
        assert_eq!(
            with_path(&rules, &project, "write", path),
            expected,
            "{path}"
        );
    }
    // Every path of one call is decided by itself.
    let grep = |paths: Value| {
        decide(
            &rules,
            &[],
            &project,
            "grep",
            &json!({ "pattern": "x", "path": paths }),
        )
    };
    assert_eq!(grep(json!(["./docs/guide"])), Action::Allow);
    assert_eq!(grep(json!(["./docs/guide", "secret"])), Action::Ask);
}

#[test]
fn a_leading_wildcard_allow_does_not_match_the_name_of_the_project() {
    let (_root, project) = project();
    let rules = [
        rule("*", "*", Action::Ask),
        rule("edit", "*project*", Action::Allow),
        rule("edit", "*.md", Action::Allow),
    ];
    assert_eq!(
        with_path(&rules, &project, "write", "docs/guide"),
        Action::Ask
    );
    assert_eq!(
        with_path(&rules, &project, "write", "./docs/new.md"),
        Action::Allow
    );
}

#[test]
fn a_remembered_path_is_allowed_in_another_spelling() {
    let (_root, project) = project();
    let rules = [rule("*", "*", Action::Ask)];
    let approved = [rule("edit", "docs/guide", Action::Allow)];
    let write = |path: &str| {
        decide(
            &rules,
            &approved,
            &project,
            "write",
            &json!({ "path": path }),
        )
    };
    assert_eq!(write("./docs/guide"), Action::Allow);
    assert_eq!(write("docs/other"), Action::Ask);
}

/// "Always allow" for one external file stores its folder, so the next file there does not ask.
#[test]
fn an_approved_external_folder_covers_its_other_files() {
    let (root, project) = project();
    let outside = root.path().join("outside");
    std::fs::create_dir(&outside).expect("outside");
    let rules = [
        rule("*", "*", Action::Allow),
        rule("external_directory", "*", Action::Ask),
    ];
    let input = |path: &Path| json!({ "path": path });
    let approved: Vec<Rule> = create_builtin_parser_registry()
        .parse(
            "write",
            &input(&outside.join("one.txt")),
            (&project, Path::new("/home/u")),
        )
        .into_iter()
        .filter(|request| request.permission == "external_directory")
        .flat_map(|request| request.always)
        .map(|pattern| rule("external_directory", &pattern, Action::Allow))
        .collect();
    let write = |path: &Path| decide(&rules, &approved, &project, "write", &input(path));
    assert_eq!(write(&outside.join("two.txt")), Action::Allow);
    assert_eq!(write(&root.path().join("two.txt")), Action::Ask);
}

/// A link inside an allowed folder grants nothing where it leads, whether the target exists yet or not.
#[cfg(unix)]
#[test]
fn an_allowed_folder_grants_nothing_through_a_link() {
    use std::os::unix::fs::symlink;
    let (_root, project) = project();
    symlink("../secret/key", project.join("docs/link")).expect("link");
    symlink("../secret/new", project.join("docs/dangling")).expect("dangling link");
    symlink("guide", project.join("docs/same")).expect("inner link");
    symlink("docs", project.join("alias")).expect("folder link");
    let rules = [
        rule("*", "*", Action::Ask),
        rule("*", "docs/**", Action::Allow),
    ];
    for tool in PATH_TOOLS {
        for (path, expected) in [
            ("docs/link", Action::Ask),
            ("docs/dangling", Action::Ask),
            ("docs/same", Action::Allow),
            ("alias/guide", Action::Allow),
        ] {
            assert_eq!(
                with_path(&rules, &project, tool, path),
                expected,
                "{tool} {path}"
            );
        }
    }
}

/// The preset layer and an untrusted project's narrowing are split off the ruleset; a link must not slip past either.
#[cfg(unix)]
#[test]
fn a_link_is_followed_on_every_rule_layer() {
    let (_root, project) = project();
    std::os::unix::fs::symlink("secret", project.join("link")).expect("link");
    let preset = |permission: &str, action| Rule {
        preset: true,
        ..rule(permission, "*", action)
    };
    let narrow = |action| Rule {
        narrow_only: true,
        ..rule("read", "secret/*", action)
    };
    for (rules, expected) in [
        (
            vec![
                preset("*", Action::Allow),
                rule("read", "secret/*", Action::Ask),
            ],
            Action::Ask,
        ),
        (
            vec![preset("*", Action::Allow), narrow(Action::Ask)],
            Action::Ask,
        ),
        (
            vec![preset("*", Action::Allow), narrow(Action::Deny)],
            Action::Deny,
        ),
    ] {
        let service = PermissionService::new(rules, Vec::new(), PermissionEventEmitter::default());
        let requests = create_builtin_parser_registry().parse(
            "read",
            &json!({ "path": "link/key" }),
            (&project, Path::new("/home/u")),
        );
        for preset_bound in [false, true] {
            let options = DecisionOptions {
                rule_aliases: requests[0].rule_aliases.clone(),
                executed: requests[0].executed.clone(),
                preset_bound,
                ..DecisionOptions::default()
            };
            assert_eq!(
                service.decide("read", "link/key", &options).action,
                expected,
                "preset_bound: {preset_bound}"
            );
        }
    }
}

/// Nothing about a path is kept from one decision to the next.
#[cfg(unix)]
#[test]
fn a_link_re_pointed_between_calls_is_judged_anew() {
    use std::os::unix::fs::symlink;
    let (_root, project) = project();
    let link = project.join("link");
    symlink("docs", &link).expect("link");
    let service = PermissionService::new(
        denied_secret().to_vec(),
        Vec::new(),
        PermissionEventEmitter::default(),
    );
    let read = || {
        let request = create_builtin_parser_registry()
            .parse(
                "read",
                &json!({ "path": "link/key" }),
                (&project, Path::new("/home/u")),
            )
            .remove(0);
        let options = DecisionOptions {
            executed: request.executed.clone(),
            ..DecisionOptions::default()
        };
        service.decide("read", "link/key", &options).action
    };
    assert_eq!(read(), Action::Allow);
    std::fs::remove_file(&link).expect("unlink");
    symlink("secret", &link).expect("relink");
    assert_eq!(read(), Action::Deny);
    // A real folder put in the link's place is that folder.
    std::fs::remove_file(&link).expect("unlink");
    std::fs::create_dir(&link).expect("folder");
    assert_eq!(read(), Action::Allow);
}

/// The store of remembered approvals is protected in a spelling relative to the session's folder.
#[test]
fn the_approvals_store_is_protected_in_a_relative_spelling() {
    let root = tempfile::tempdir().expect("root");
    let agent = root.path().join("agent");
    let project = root.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    let store = maho_ext_permission_system::storage::approved_store_real_path(&agent, &project);
    std::fs::create_dir_all(store.parent().expect("store folder")).expect("store folder");
    std::fs::write(&store, "").expect("store");
    let cwd = store.parent().expect("store folder");
    let name = store.file_name().expect("store name").to_string_lossy();
    let service = PermissionService::new(
        vec![rule("*", "*", Action::Allow)],
        Vec::new(),
        PermissionEventEmitter::default(),
    )
    .with_store_paths(&agent, &project);
    let written = format!("./{name}");
    for request in create_builtin_parser_registry().parse(
        "write",
        &json!({ "path": written }),
        (cwd, Path::new("/home/u")),
    ) {
        let options = DecisionOptions {
            rule_aliases: request.rule_aliases.clone(),
            executed: request.executed.clone(),
            ..DecisionOptions::default()
        };
        assert_eq!(
            service.decide("edit", &written, &options).action,
            Action::Deny
        );
    }
}

/// "Allow always" for `~/x` stores the text `~/x`. It means the home directory, never a folder or link of the project
/// that is named `~`.
#[cfg(unix)]
#[test]
fn a_remembered_home_path_grants_the_home_directory_and_nothing_in_the_project() {
    let (_root, project) = project();
    std::os::unix::fs::symlink("secret", project.join("~")).expect("link");
    // The tools read `~` from this variable.
    let home = PathBuf::from(std::env::var_os("HOME").expect("home"));
    let rules = [
        rule("*", "*", Action::Ask),
        rule("external_directory", "*", Action::Allow),
    ];
    let write = |remembered: &str, path: &str| {
        decide_at(
            &rules,
            &[rule("edit", remembered, Action::Allow)],
            (&project, &home),
            "write",
            &json!({ "path": path }),
        )
    };
    let in_home = |name: &str| home.join(name).display().to_string();
    for remembered in ["~/mhc-absent/key", "~/mhc-absent/*"] {
        for path in ["~/mhc-absent/key", in_home("mhc-absent/key").as_str()] {
            assert_eq!(
                write(remembered, path),
                Action::Allow,
                "{remembered} {path}"
            );
        }
        assert_eq!(write(remembered, "~/other/key"), Action::Ask);
    }
    assert_eq!(write("~/key", "secret/key"), Action::Ask);
    assert_eq!(write("~/*", "secret/key"), Action::Ask);
}

/// A patch opens `~/x` in the home directory like the other tools, so an answer for one holds for the other.
#[cfg(unix)]
#[test]
fn a_patch_and_a_write_of_a_home_path_share_an_approval() {
    let (_root, project) = project();
    let home = PathBuf::from(std::env::var_os("HOME").expect("home"));
    let rules = [
        rule("*", "*", Action::Ask),
        rule("external_directory", "*", Action::Allow),
    ];
    let patch =
        json!({ "input": "*** Begin Patch\n*** Add File: ~/mhc-absent/key\n+x\n*** End Patch" });
    let write = json!({ "path": "~/mhc-absent/key" });
    let remember = |tool: &str, input: &Value| -> Vec<Rule> {
        create_builtin_parser_registry()
            .parse(tool, input, (&project, &home))
            .into_iter()
            .filter(|request| request.permission == "edit")
            .flat_map(|request| request.always)
            .map(|pattern| rule("edit", &pattern, Action::Allow))
            .collect()
    };
    let decide = |approved: &[Rule], tool: &str, input: &Value| {
        decide_at(&rules, approved, (&project, &home), tool, input)
    };
    let (patched, written) = (remember("apply_patch", &patch), remember("write", &write));
    assert_eq!(decide(&patched, "apply_patch", &patch), Action::Allow);
    assert_eq!(decide(&written, "write", &write), Action::Allow);
    assert_eq!(decide(&patched, "write", &write), Action::Allow);
    assert_eq!(decide(&written, "apply_patch", &patch), Action::Allow);
    let elsewhere = json!({ "input": "*** Begin Patch
*** Add File: mhc-absent/key
+x
*** End Patch" });
    assert_eq!(decide(&patched, "apply_patch", &elsewhere), Action::Ask);
}
