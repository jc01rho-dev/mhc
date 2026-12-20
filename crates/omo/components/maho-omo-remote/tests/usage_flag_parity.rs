//! Port of omo's `remote-usage.test.ts` (upstream commit 034d87e896): for each session verb
//! (open, send, close) the accepted flags are asserted to appear in both `verb_usage(verb)`
//! and `remote_usage()`, after parsing a sample argument list with the fork's real parse
//! entry point. The fork's parser accepts fewer flags than upstream: open takes
//! `--project`/`--model`, send takes `--timeout`/`--steer`/`--follow-up`/`--no-wait`
//! (`--steer` and `--follow-up` are mutually exclusive, so two samples cover both), and
//! close takes only `--force` (upstream's `--graceful`/`--wait-ms` are not accepted by the
//! fork and stay undocumented).
//!
//! The private `session_flags` table in `src/args.rs` is not reachable from integration
//! tests, so the accepted flag lists are hard-coded from its rows.

use maho_omo_remote::args::parse;
use maho_omo_remote::usage::{remote_usage, verb_usage};

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

fn assert_flags_are_documented(verb: &str, flags: &[&str]) {
    let verb_usage_text = verb_usage(verb);
    let all_usage = remote_usage();
    for &flag in flags {
        assert!(
            verb_usage_text.contains(flag),
            "{verb} verb usage is missing accepted flag {flag}"
        );
        assert!(
            all_usage.contains(flag),
            "remote usage is missing accepted flag {flag}"
        );
    }
}

#[test]
fn open_accepted_flags_are_documented() {
    let parsed = parse(&argv(&[
        "open",
        "dev-a",
        "--project",
        "/repo",
        "--model",
        "openai/gpt-5",
    ]))
    .expect("open sample arguments parse");
    assert!(parsed.session.is_some());
    assert_flags_are_documented("open", &["--project", "--model"]);
}

#[test]
fn send_accepted_flags_are_documented() {
    // --steer and --follow-up are mutually exclusive, so two samples cover both.
    let steer = parse(&argv(&[
        "send",
        "dev-a/sess-1",
        "hello",
        "--steer",
        "--no-wait",
        "--timeout",
        "30",
    ]))
    .expect("steer sample arguments parse");
    assert!(steer.session.is_some());

    let follow_up = parse(&argv(&[
        "send",
        "dev-a/sess-1",
        "hello",
        "--follow-up",
        "--no-wait",
        "--timeout",
        "30",
    ]))
    .expect("follow-up sample arguments parse");
    assert!(follow_up.session.is_some());

    assert_flags_are_documented(
        "send",
        &["--timeout", "--steer", "--follow-up", "--no-wait"],
    );
}

#[test]
fn close_accepted_flags_are_documented() {
    let parsed =
        parse(&argv(&["close", "dev-a/sess-1", "--force"])).expect("close sample arguments parse");
    assert!(parsed.session.is_some());
    assert_flags_are_documented("close", &["--force"]);
}
