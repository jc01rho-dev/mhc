// Port of the five upstream check-test-junk fixed-sleep delay-rule commits:
// 20ea026494, 6e145d6811, 99b816311b, 221745f0e0, 810b26b5f3. Each test drives
// the shipped scanner CLI on fixtures written into a tempdir, keeping every
// upstream case's input text and expected verdict verbatim. The module is
// registered in tests/main.rs by the coordinator.

use crate::support::{find_bun, skills_root};

use std::path::Path;
use std::process::Command;

const CHECK_TEST_JUNK: &str = "programming/scripts/typescript/check-test-junk.ts";

struct CliResult {
    code: i32,
    findings: Vec<(u64, String)>,
}

/// The four sleep-call forms the upstream table exercises, interpolated and
/// joined exactly like the upstream `writeFileSync(... [ ... ].join("\n"))`.
/// `delay` is inserted verbatim and may contain comment trivia or newlines.
fn delay_fixture(delay: &str) -> String {
    [
        format!("await new Promise(resolve => setTimeout(resolve, {delay}))"),
        format!("await new Promise(finish => setTimeout(finish, {delay}))"),
        format!("await Bun.sleep({delay})"),
        format!("await sleep({delay})"),
    ]
    .join("\n")
}

/// Write `root/<relative>`, run the shipped scanner with the same relative
/// invocation the upstream bun test uses (`--json <relative>`, cwd = root),
/// and collect the exit code plus `(line, rule)` findings.
fn write_and_run(bun: &Path, root: &Path, relative: &str, content: &str) -> CliResult {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create fixture directory");
    }
    std::fs::write(&path, content).expect("write fixture file");

    let cli = skills_root().join(CHECK_TEST_JUNK);
    let output = Command::new(bun)
        .arg(&cli)
        .arg("--json")
        .arg(relative)
        .current_dir(root)
        .output()
        .expect("spawn check-test-junk.ts");

    let code = output.status.code().expect("scanner exit code");
    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("parse scanner JSON output");
    let findings = parsed["findings"]
        .as_array()
        .expect("findings is an array")
        .iter()
        .map(|finding| {
            let line = finding["line"].as_u64().expect("finding line is a number");
            let rule = finding["rule"]
                .as_str()
                .expect("finding rule is a string")
                .to_owned();
            (line, rule)
        })
        .collect();

    CliResult { code, findings }
}

/// One row of the upstream delay table: reported delays exit 1 with
/// `fixed-sleep` on all four fixture lines; exempt delays exit 0 with none.
fn assert_delay_case(bun: &Path, root: &Path, delay: &str, reported: bool) {
    let result = write_and_run(bun, root, "src/delay.test.ts", &delay_fixture(delay));

    if reported {
        assert_eq!(
            result.code, 1,
            "delay {delay:?} should exit 1 with findings"
        );
        let expected: Vec<(u64, String)> = (1u64..=4)
            .map(|line| (line, "fixed-sleep".to_owned()))
            .collect();
        assert_eq!(
            result.findings, expected,
            "delay {delay:?} should report fixed-sleep on lines 1-4"
        );
    } else {
        assert_eq!(result.code, 0, "delay {delay:?} should exit 0");
        assert!(
            result.findings.is_empty(),
            "delay {delay:?} expected no findings, got {:?}",
            result.findings
        );
    }
}

/// 20ea026494: expression-based delays (named, additive expression,
/// fractional, hexadecimal) are reported while the literal zero tick yield,
/// a trailing-space zero and a zero followed by another argument stay clean.
/// Ports the initial seven cases of the upstream test
/// "#when delays are expressions #then they are reported while literal zero
/// still yields a tick".
#[test]
fn expression_delays_are_reported_while_literal_zero_still_yields_a_tick() {
    let Some(bun) = find_bun() else {
        return;
    };
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();

    for (delay, reported) in [
        ("POLL_MS", true),
        ("0 + 1", true),
        ("0.5", true),
        ("0x10", true),
        ("0", false),
        ("0 ", false),
        ("0, value", false),
    ] {
        assert_delay_case(&bun, root, delay, reported);
    }
}

/// 6e145d6811: a literal zero tick yield split across source lines by a
/// newline keeps its end-of-line zero-argument boundary and is not reported.
/// Ports the `["0\n", false]` row added to the same upstream delay test.
#[test]
fn multiline_zero_delay_tick_yield_is_preserved() {
    let Some(bun) = find_bun() else {
        return;
    };
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();

    assert_delay_case(&bun, root, "0\n", false);
}

/// 99b816311b: inline comment trivia around a literal zero is exempt, but a
/// commented named delay and a nonzero expression after a commented zero are
/// still reported. Ports the six rows this commit added to the delay test.
#[test]
fn commented_zero_delay_is_exempt_but_named_and_nonzero_expressions_report() {
    let Some(bun) = find_bun() else {
        return;
    };
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();

    for (delay, reported) in [
        ("/* ms */ 0", false),
        ("0 /* yield one tick */", false),
        ("0 // yield one tick\n", false),
        ("// ms\n0", false),
        ("/* ms */ POLL_MS", true),
        ("0 /* ms */ + 1", true),
    ] {
        assert_delay_case(&bun, root, delay, reported);
    }
}

/// 221745f0e0: many adjacent block comments must not let a named delay hide
/// (the comment match is bounded at its terminator), while the independent
/// zero control remains exempt. Ports the standalone upstream test
/// "#when many comments precede a delay #then a named delay is still reported
/// and zero remains exempt".
#[test]
fn many_adjacent_comments_still_report_a_named_delay_and_exempt_zero() {
    let Some(bun) = find_bun() else {
        return;
    };
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();

    let comments = "/* c */ ".repeat(28);
    let content = format!("await Bun.sleep({comments}POLL_MS)\nawait Bun.sleep({comments}0)\n");
    let result = write_and_run(&bun, root, "src/comments.test.ts", &content);

    assert_eq!(
        result.code, 1,
        "named delay behind 28 adjacent comments should exit 1"
    );
    assert_eq!(
        result.findings,
        [(1u64, "fixed-sleep".to_owned())],
        "only the named-delay line is reported; the zero control stays exempt"
    );
}

/// 810b26b5f3: comment-only argument prefixes and unfinished block-comment
/// suffixes around a zero carry no real delay token and remain tick yields.
/// Ports the five rows this commit added to the delay test.
#[test]
fn comment_only_trivia_and_unfinished_comment_suffix_around_zero_remain_exempt() {
    let Some(bun) = find_bun() else {
        return;
    };
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();

    for (delay, reported) in [
        ("/* ms */\n0", false),
        ("/* ms\n */ 0", false),
        ("/* one */ /* two */\n0", false),
        ("0 /* ms\n */", false),
        ("/* ms */ 0 /* one\n */", false),
    ] {
        assert_delay_case(&bun, root, delay, reported);
    }
}
