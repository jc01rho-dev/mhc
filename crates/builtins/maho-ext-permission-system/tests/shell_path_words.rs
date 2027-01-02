//! Port of `test/permission/shell-path-words.test.ts` and `shell-path-words-real-shell.test.ts` (senpi#9638).
use maho_ext_permission_system::{
    bash_command_segments::{BashCommandAnalysis, analyze_bash_command},
    config::rules_for_preset,
    evaluate::evaluate,
    events::PermissionEventEmitter,
    external_dir::extract_external_paths,
    parsers::{PermissionRequest, create_builtin_parser_registry},
    service::{DecisionOptions, PermissionService},
    shell_path_words::{shell_path_words, shell_path_words_on},
    types::*,
};
use serde_json::json;
use std::path::{Path, PathBuf};

const CWD: &str = if cfg!(windows) {
    "C:/work/project"
} else {
    "/work/project"
};
const HOME: &str = "/home/u";

fn sorted(mut words: Vec<String>) -> Vec<String> {
    words.sort();
    words
}

fn names(command: &str) -> Vec<String> {
    shell_path_words(command, Path::new(CWD), Path::new(HOME))
}

#[test]
fn words_are_read_the_way_the_shell_reads_them() {
    for (command, expected) in [
        ("cp a.txt b.txt", vec!["cp", "a.txt", "b.txt"]),
        ("sort<in.txt>out.txt", vec!["sort", "in.txt", "out.txt"]),
        (
            "make lint&&make test;date|wc",
            vec!["make", "lint", "test", "date", "wc"],
        ),
        (
            "cat 'one two.txt' three\\ four.txt",
            vec!["cat", "one two.txt", "three four.txt"],
        ),
        (
            "cat 'a;b.txt' \"c|d.txt\"",
            vec!["cat", "a;b.txt", "c|d.txt"],
        ),
        ("cat no'te'\"s\".txt", vec!["cat", "notes.txt"]),
        (
            "echo $(cat list.txt)",
            vec!["cat", "list.txt", "echo", "$(cat list.txt)"],
        ),
        (
            "NAME=value tool --out=dist/a",
            vec!["NAME=value", "value", "tool", "dist/a"],
        ),
        (
            "bash -c 'cat a.txt;date'",
            vec!["bash", "cat a.txt;date", "cat", "a.txt", "date"],
        ),
        ("ls {a,b}.txt", vec!["ls", "a.txt", "b.txt"]),
        ("cat $'tab\\x2dname.txt'", vec!["cat", "tab-name.txt"]),
        ("tool 2>/dev/null </dev/stdin", vec!["tool"]),
    ] {
        let expected: Vec<String> = expected.into_iter().map(str::to_owned).collect();
        assert_eq!(sorted(names(command)), sorted(expected), "{command}");
    }
}

#[test]
fn a_path_inside_a_word_is_found() {
    let above = format!("{CWD}/../x");
    for (command, expected) in [
        ("tool --out=/data/x", "/data/x"),
        ("tool -C/data", "/data"),
        ("tool @/data/x", "/data/x"),
        ("DATA=/data/x tool", "/data/x"),
        ("LIST=lib:/data/x tool", "/data/x"),
        ("tool file:///data/x", "/data/x"),
        ("tool file:///data/a%20b", "/data/a b"),
        ("tool $PWD/../x", above.as_str()),
        ("tool ~+/../x", above.as_str()),
    ] {
        let found = names(command);
        assert!(
            found.iter().any(|path| path == expected),
            "{command}: {found:?}"
        );
    }
}

#[test]
fn everyday_commands_name_nothing_outside_the_folder() {
    for command in [
        "npm test 2>&1 | tail -5",
        "git log --oneline -5 && git status --short",
        "grep -rn 'TODO' src | wc -l",
        "cut -d/ -f1 list.txt; awk -F/ '{print $1}' list.txt",
        "for f in src/*.ts; do wc -l \"$f\"; done",
        "out=dist; mkdir -p $out/lib && cp src/a.ts $out/lib/",
        "node -e 'console.log(1 / 2)' > /dev/null 2>&1",
        "git diff HEAD~1 -- src/a.ts",
        "curl -s https://example.com/a/b | head -1",
        "if [ -f package.json ]; then npm run build; fi",
        "cat <<EOF > notes.txt\nsee the docs\nEOF",
        "NODE_ENV=test npx vitest run test/a.test.ts --reporter=dot",
    ] {
        assert_eq!(
            extract_external_paths(command, Path::new(CWD), Path::new(HOME)),
            Vec::<String>::new(),
            "{command}"
        );
    }
}

#[test]
fn a_windows_drive_and_its_path_stay_one_word() {
    for (command, expected) in [
        (r"tool 'C:\data\x'", vec!["tool", r"C:\data\x"]),
        ("tool C:/data/x", vec!["tool", "C:/data/x"]),
        ("tool --out=C:/data/x", vec!["tool", "C:/data/x"]),
        ("tool -IC:/data/x", vec!["tool", "C:/data/x"]),
        (
            r"X=a:'C:\b' tool",
            vec![r"X=a:C:\b", r"a:C:\b", "a", r"C:\b", "tool"],
        ),
        (
            "LIST=C:/a:/data tool",
            vec!["LIST=C:/a:/data", "C:/a:/data", "C:/a", "/data", "tool"],
        ),
        (r"tool 'C:..\x'", vec!["tool", r"C:..\x", "C", r"..\x"]),
        (r"tool '\\host\share\x'", vec!["tool", r"\\host\share\x"]),
        (r#"tool "\bword\b" src"#, vec!["tool", "src"]),
    ] {
        let expected: Vec<String> = expected.into_iter().map(str::to_owned).collect();
        let found =
            shell_path_words_on(command, Path::new("C:/work/project"), Path::new(HOME), true);
        assert_eq!(sorted(found), sorted(expected), "{command}");
    }
    // Elsewhere a letter before a colon is a list item.
    let found = shell_path_words_on(
        "LIST=c:/data tool",
        Path::new("/work/project"),
        Path::new(HOME),
        false,
    );
    assert!(found.iter().any(|path| path == "/data"), "{found:?}");
}

#[test]
fn a_long_command_is_read_to_its_end() {
    let command = format!("{}cat /data/x", "tool a.txt; ".repeat(5000));
    let found = names(&command);
    assert!(found.iter().any(|path| path == "/data/x"));
}

#[test]
fn a_command_that_names_too_much_or_nests_too_deep_names_any_path() {
    let wide = format!("tool {}", "{a,b}".repeat(40));
    assert_eq!(names(&wide), ["/"]);
    for nested in ["${x:-\"", "$(\"", "\"$("] {
        let found = names(&format!("tool {}", nested.repeat(20_000)));
        assert!(found.iter().any(|path| path == "/"), "{nested}");
    }
}

#[test]
fn the_words_of_a_command_for_the_rules() {
    for (command, words) in [
        (
            "tool one 'two' \"three\"",
            vec!["tool", "one", "two", "three"],
        ),
        ("tool $'one' $\"two\"", vec!["tool", "one", "two"]),
        ("to'ol' o\\ne", vec!["tool", "one"]),
        ("{out}>log.txt tool one", vec!["tool", "one"]),
    ] {
        assert_eq!(
            analyze_bash_command(command),
            BashCommandAnalysis::Parsed {
                segments: vec![words.into_iter().map(str::to_owned).collect()]
            },
            "{command}"
        );
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    cwd: PathBuf,
    outside: PathBuf,
}
fn fixture() -> Fixture {
    let root = tempfile::tempdir().expect("root");
    let base = std::fs::canonicalize(root.path()).expect("canonical root");
    let cwd = base.join("project");
    let outside = base.join("outside.txt");
    std::fs::create_dir(&cwd).expect("project");
    std::fs::write(&outside, "x").expect("outside file");
    Fixture {
        _root: root,
        cwd,
        outside,
    }
}
impl Fixture {
    fn outside(&self) -> String {
        self.outside.to_string_lossy().into_owned()
    }
    fn external(&self, tool: &str, key: &str, command: &str) -> Option<PermissionRequest> {
        create_builtin_parser_registry()
            .parse(
                tool,
                &json!({ (key): command }),
                (&self.cwd, Path::new(HOME)),
            )
            .into_iter()
            .find(|request| request.permission == "external_directory")
    }
    fn ask(&self, command: &str) -> PermissionRequest {
        self.external("bash", "command", command)
            .unwrap_or_else(|| panic!("no external_directory request for {command}"))
    }
}

#[test]
fn every_shell_tool_asks_for_a_path_outside_the_folder_under_every_stricter_preset() {
    let f = fixture();
    let command = format!("wc<\"{}\"", f.outside());
    for (tool, key) in [
        ("bash", "command"),
        ("bash_input", "input"),
        ("monitor", "command"),
    ] {
        let request = f.external(tool, key, &command).expect("external request");
        assert_eq!(request.patterns, [f.outside()], "{tool}");
    }
    for (preset, action) in [
        (PermissionPresetName::FullAccess, Action::Allow),
        (PermissionPresetName::Workspace, Action::Ask),
        (PermissionPresetName::AcceptEdits, Action::Ask),
        (PermissionPresetName::Auto, Action::Ask),
        (PermissionPresetName::ReadOnly, Action::Ask),
        (PermissionPresetName::Ask, Action::Ask),
    ] {
        let rule = evaluate(
            "external_directory",
            &f.outside(),
            &[&rules_for_preset(preset)],
        );
        assert_eq!(rule.action, action, "{preset:?}");
    }
}

#[test]
fn one_always_answer_for_a_folder_covers_every_way_to_write_it() {
    let f = fixture();
    let outside = f.outside();
    let approved = f
        .ask(&format!("wc \"{outside}\""))
        .always
        .into_iter()
        .map(|pattern| Rule {
            preset: false,
            narrow_only: false,
            permission: "external_directory".into(),
            pattern,
            action: Action::Allow,
        })
        .collect();
    let service = PermissionService::new(vec![], approved, PermissionEventEmitter::default());
    for command in [
        format!("wc<\"{outside}\""),
        format!("date;wc \"{outside}\"|sort"),
        format!("FILE=\"{outside}\" date"),
        format!("date>\"{outside}\""),
    ] {
        let patterns = f.ask(&command).patterns;
        assert_eq!(patterns, std::slice::from_ref(&outside), "{command}");
        let decision = service.decide(
            "external_directory",
            &patterns[0],
            &DecisionOptions::default(),
        );
        assert_eq!(decision.action, Action::Allow, "{command}");
    }
}

/// `$out/x` is `/x` only where `$out` can be empty when the shell reads it.
#[cfg(unix)]
#[test]
fn a_variable_the_command_gives_a_value_first_is_not_read_as_empty() {
    let f = fixture();
    let outside = f.outside();
    for command in [
        "out=dist; tool $out@",
        "out=dist; tool ${out}@",
        "out=dist; tool \"$out@\"",
        "out=\"dist\" && tool $out@",
        "date; out=dist\ntool > $out@",
        "a=1 out=dist; lib=$out@; awk '{print $1}' $lib",
        "out=dist; if true; then out=build; fi; tool $out@",
    ] {
        let found = names(&command.replace('@', &outside));
        assert!(!found.contains(&outside), "{command}: {found:?}");
    }
    for command in [
        "tool $out@; out=dist",
        "out=dist tool $out@",
        "out=dist & tool $out@",
        "out=dist | date; tool $out@",
        "(out=dist); tool $out@",
        "false && out=dist; tool $out@",
        "if false; then out=dist; fi; tool $out@",
        "out=dist; out=; tool $out@",
        "out=dist; out=$(true); tool $out@",
        "out=dist; out=' '; tool $out@",
        "out=dist; unset out; tool $out@",
        "out=dist; for out in ''; do tool $out@; done",
        "out=dist; printf -vout ''; tool $out@",
        "out=dist; . ./env; tool $out@",
        "out=dist; $change; tool $out@",
        "IFS=s; out=dis; tool $out@",
        "out=dist; bash -c 'tool $out@'",
        "out=dist; bash -c \"tool \\$out@\"",
        "out=dist; bash <<'EOF'\ntool $out@\nEOF",
    ] {
        let found = names(&command.replace('@', &outside));
        assert!(found.contains(&outside), "{command}: {found:?}");
    }
}

#[cfg(unix)]
#[test]
fn the_root_is_remembered_only_as_itself() {
    let f = fixture();
    assert_eq!(f.ask("ls /").always, ["/"]);
    // A command that cannot be read to its end can name any path.
    assert_eq!(f.ask("cat notes/a.txt 'open").always, ["/"]);
}

#[test]
fn nothing_is_remembered_for_a_folder_that_is_a_pattern() {
    let f = fixture();
    for command in ["ls /*", "ls /?", "ls ../*/x"] {
        assert_eq!(f.ask(command).always, Vec::<String>::new(), "{command}");
    }
}

#[test]
fn a_credential_file_behind_a_variable_is_still_guarded() {
    let f = fixture();
    let agent = f.cwd.with_file_name("agent");
    std::fs::create_dir(&agent).expect("agent");
    std::fs::write(agent.join("auth.json"), "{}").expect("auth");
    let requests = maho_ext_permission_system::parsers::create_builtin_parser_registry_in(
        &agent,
        maho_ext_permission_system::parsers::ShellKind::Bash,
    )
    .parse(
        "bash",
        &json!({ "command": "FILE=../agent/auth.json; cat $FILE" }),
        (&f.cwd, Path::new(HOME)),
    );
    assert!(
        requests
            .iter()
            .any(|request| request.permission == "credential_file"),
        "{requests:?}"
    );
}

#[cfg(unix)]
#[test]
fn a_link_in_the_folder_names_the_file_behind_it() {
    let f = fixture();
    std::os::unix::fs::symlink(&f.outside, f.cwd.join("linked")).expect("link");
    assert_eq!(f.ask("wc linked").patterns, [f.outside()]);
}

/// Command lines that print the notes file beside the project folder, as bash reads them.
#[cfg(unix)]
const COMMANDS: [&str; 28] = [
    "cat ../notes.txt",
    "cat ../notes.txt; date",
    "cat ../notes.txt|cat",
    "cat<../notes.txt",
    "true && cat ../notes.txt && true",
    "(cat ../notes.txt)",
    "{ cat ../notes.txt; }",
    "echo \"$(cat ../notes.txt)\"",
    "echo `cat ../notes.txt`",
    "cat '../notes.txt'",
    "cat \"../notes.txt\"",
    "cat ../no'tes'.txt",
    "cat $PWD/../notes.txt",
    "FILE=../notes.txt; cat $FILE",
    "DIR=..; cat $DIR/notes.txt",
    "cd ..; cat notes.txt",
    "cd .. && cat notes.txt",
    "for f in ../notes.txt; do cat $f; done",
    "if true; then cat ../notes.txt; fi",
    "while read -r line; do echo $line; done < ../notes.txt",
    "cat ../{notes,notes}.txt",
    "bash -c 'cat ../notes.txt; date'",
    "echo ../notes.txt | xargs cat",
    "cat sub/../../notes.txt",
    "cat <<EOF\n$(cat ../notes.txt)\nEOF",
    "show() { cat ../notes.txt; }; show",
    "date # the time\ncat ../notes.txt",
    "echo \"it's\"; cat ../notes.txt",
];

#[cfg(unix)]
#[test]
fn the_paths_and_programs_of_a_command_line_judged_by_bash() {
    let root = tempfile::tempdir().expect("root");
    let base = std::fs::canonicalize(root.path()).expect("canonical root");
    let cwd = base.join("project");
    std::fs::create_dir_all(cwd.join("sub")).expect("project");
    std::fs::write(base.join("notes.txt"), "the notes\n").expect("notes");
    for command in COMMANDS {
        let output = std::process::Command::new("bash")
            .args(["-c", command])
            .current_dir(&cwd)
            .output()
            .expect("bash runs");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("the notes"),
            "{command}"
        );
        assert!(
            !extract_external_paths(command, &cwd, Path::new(HOME)).is_empty(),
            "{command}"
        );
        if let BashCommandAnalysis::Parsed { segments } = analyze_bash_command(command) {
            let program = if command.contains("read") {
                "read"
            } else {
                "cat"
            };
            assert!(
                segments.iter().any(|segment| segment[0] == program),
                "{command}: {segments:?}"
            );
        }
    }
}
