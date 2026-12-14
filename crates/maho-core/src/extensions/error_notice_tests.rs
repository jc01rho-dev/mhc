use super::*;
use maho_ext_api::UserFacingErrorInfo;
use serde_json::json;

const LOG: &str = "~/.maho/agent/maho-debug.log";
const HOME: &str = "/home/tester";

fn failure(extension_path: &str, event: &str, error: &str) -> ExtensionError {
    ExtensionError {
        extension_path: extension_path.to_owned(),
        event: event.to_owned(),
        error: error.to_owned(),
        stack: None,
        user_facing: None,
    }
}

fn coded_failure() -> ExtensionError {
    ExtensionError {
        stack: Some("Error: raw\n    at finish (omo-computer-use.js:178:40)".to_owned()),
        user_facing: Some(UserFacingErrorInfo {
            code: "COMPUTER_LAUNCH_CONTEXT_REQUIRED".to_owned(),
            message: "Cannot start.".to_owned(),
            action: Some("Restart it.".to_owned()),
            docs_url: None,
        }),
        ..failure(
            "/opt/app/omo.js",
            "tool_activated",
            "COMPUTER_LAUNCH_CONTEXT_REQUIRED: raw text",
        )
    }
}

fn unexpected(notice: ExtensionErrorNotice) -> (String, String, String, Option<String>) {
    match notice {
        ExtensionErrorNotice::Unexpected {
            source,
            title,
            detail,
            log_path,
        } => (source, title, detail, log_path),
        other => panic!("expected an unexpected-failure notice, got {other:?}"),
    }
}

#[test]
fn source_name_is_the_extension_name_never_its_path() {
    for (path, name) in [
        (
            "/opt/app/node_modules/omo-ai/plugin/extensions/omo.js",
            "omo",
        ),
        ("/home/user/.senpi/extensions/my-ext/index.ts", "my-ext"),
        ("C:\\Users\\me\\.senpi\\extensions\\win-ext.ts", "win-ext"),
        ("<inline:failing>", "<inline:failing>"),
        ("<runtime>", "the session runtime"),
        ("runtime", "the session runtime"),
        ("command:computer", "/computer"),
        ("command:", "a command"),
        ("", "an extension"),
    ] {
        assert_eq!(extension_source_name(path), name, "{path}");
    }
}

#[test]
fn a_coded_failure_is_a_user_notice_carrying_the_contract() {
    let notice = describe_extension_error(&coded_failure(), Some(LOG));
    assert_eq!(
        notice,
        ExtensionErrorNotice::User {
            source: "omo".to_owned(),
            title: "Cannot start.".to_owned(),
            detail: Some("Restart it.".to_owned()),
            code: "COMPUTER_LAUNCH_CONTEXT_REQUIRED".to_owned(),
            docs_url: None,
        }
    );
    let lines = extension_error_notice_lines(&notice);
    assert_eq!(lines.first().map(String::as_str), Some("Cannot start."));
    assert!(lines.iter().any(|line| line == "Restart it."));
    assert!(lines.last().is_some_and(|line| {
        line.contains("omo") && line.contains("COMPUTER_LAUNCH_CONTEXT_REQUIRED")
    }));
    assert!(lines.iter().all(|line| !line.contains("raw text")));
    assert!(lines.iter().all(|line| !line.contains("finish")));
}

#[test]
fn a_malformed_contract_falls_back_to_the_unexpected_notice() {
    let mut malformed = coded_failure();
    malformed.user_facing = Some(UserFacingErrorInfo {
        code: "not a code".to_owned(),
        message: "m".to_owned(),
        action: None,
        docs_url: None,
    });
    assert!(matches!(
        describe_extension_error(&malformed, Some(LOG)),
        ExtensionErrorNotice::Unexpected { .. }
    ));
}

#[test]
fn a_docs_link_is_part_of_the_user_notice_lines() {
    let mut linked = coded_failure();
    linked.user_facing = Some(UserFacingErrorInfo {
        code: "C".to_owned(),
        message: "m".to_owned(),
        action: None,
        docs_url: Some("https://example.com/help".to_owned()),
    });
    let notice = describe_extension_error(&linked, None);
    assert!(matches!(
        &notice,
        ExtensionErrorNotice::User { docs_url: Some(url), .. } if url == "https://example.com/help"
    ));
    assert!(
        extension_error_notice_lines(&notice)
            .iter()
            .any(|line| line.contains("https://example.com/help"))
    );
}

#[test]
fn an_uncoded_failure_keeps_the_first_line_with_paths_cut_to_file_names() {
    let raw = failure(
        "/opt/app/omo.js",
        "session_start",
        "ENOENT: open '/Users/someone/.omo/state/cache.json' (run /login first)\n    at open (node:fs:1:1)",
    );
    let (source, title, detail, log_path) = unexpected(describe_extension_error(&raw, Some(LOG)));
    assert_eq!(source, "omo");
    assert!(title.contains(&source));
    assert!(detail.contains("cache.json"));
    assert!(detail.contains("session_start"));
    assert!(!detail.contains("someone"));
    assert!(!detail.contains("node:fs"));
    assert_eq!(log_path.as_deref(), Some(LOG));
}

#[test]
fn an_uncoded_failure_lists_title_reason_and_the_log_location() {
    let raw = failure("/opt/app/omo.js", "input", "boom");
    let with_log = extension_error_notice_lines(&describe_extension_error(&raw, Some(LOG)));
    assert_eq!(with_log.len(), 3);
    assert!(with_log.last().is_some_and(|line| line.contains(LOG)));
    let without_log = extension_error_notice_lines(&describe_extension_error(&raw, None));
    assert_eq!(without_log.len(), 2);
}

#[test]
fn a_failure_without_an_event_names_no_event() {
    let raw = failure("/opt/app/omo.js", "", "boom");
    let (_, _, detail, _) = unexpected(describe_extension_error(&raw, None));
    assert_eq!(detail, "boom");
}

#[test]
fn a_drive_path_and_a_long_reason_stay_out_of_the_notice() {
    let raw = failure(
        "x.rs",
        "input",
        &format!("bad C:\\Users\\me\\secret\\file.txt {}", "y".repeat(400)),
    );
    let (_, _, detail, _) = unexpected(describe_extension_error(&raw, None));
    assert!(detail.contains("bad file.txt"));
    assert!(!detail.contains("Users"));
    assert!(detail.chars().count() <= 260);
}

#[test]
fn control_sequences_a_failure_carries_never_reach_the_notice() {
    let raw = failure(
        "/ext\u{1b}]52;c;Zm9v\u{7}.ts",
        "tool\u{1b}[31m_call",
        "Overloaded\u{1b}]0;pwned\u{1b}\\\u{1b}[31mred\u{1b}[0m\u{9b}2Jtail\0",
    );
    let notice = describe_extension_error(&raw, Some(LOG));
    let lines = extension_error_notice_lines(&notice);
    assert!(lines.iter().all(|line| {
        !line
            .chars()
            .any(|c| matches!(c, '\0'..='\u{8}' | '\u{b}'..='\u{1f}' | '\u{7f}'..='\u{9f}'))
    }));
    let (source, _, detail, _) = unexpected(notice);
    assert_eq!(source, "ext");
    assert!(detail.contains("Overloadedredtail"));
    assert!(detail.contains("tool_call"));
}

#[test]
fn paths_are_cut_to_file_names_including_spaces_quotes_unc_and_file_urls() {
    for (message, expected) in [
        (
            "open /home/tester/My Docs/secret/x.json failed",
            "open x.json failed",
        ),
        (
            "open C:\\Users\\tester\\My Docs\\x.json failed",
            "open x.json failed",
        ),
        (
            "open '/opt/My App/data/x.json' failed",
            "open 'x.json' failed",
        ),
        ("open \\\\server\\share\\x.txt failed", "open x.txt failed"),
        ("load file:///home/tester/a b/c.ts:3:4", "load c.ts:3:4"),
        ("write failed:/srv/home/tester/x.txt", "write failed:x.txt"),
        (
            "read data/vault/secret.txt failed",
            "read secret.txt failed",
        ),
        (
            "read ..\\data\\vault\\secret.txt failed",
            "read secret.txt failed",
        ),
        (
            "open 'data/vault/secret.txt' failed",
            "open 'secret.txt' failed",
        ),
        (
            "open /home/tester/My Docs/secret: denied",
            "open secret: denied",
        ),
        ("open /home/tester/My Docs/secret", "open secret"),
    ] {
        let home = if message.contains("C:\\") {
            "C:\\Users\\tester"
        } else {
            HOME
        };
        let reason = extension_error_reason_under(message, home);
        assert_eq!(reason, expected, "{message}");
        assert!(!reason.contains("tester"), "{reason}");
    }
}

#[test]
fn prose_and_urls_are_not_read_as_paths() {
    for message in [
        "retry and/or restart",
        "see https://example.com/a/b/c for help",
        "ENOENT: no such file (run /login first)",
        "status: 3 of 5",
    ] {
        assert_eq!(
            extension_error_reason_under(message, HOME),
            message,
            "{message}"
        );
    }
}

#[test]
fn a_source_name_is_one_short_line() {
    for (path, name) in [
        ("/opt/app/my\next\t.js", "my ext"),
        ("/opt/app/a\r\n\t b\u{2028}c/index.ts", "a b c"),
        ("command:go\n  now\u{1b}[31m", "/go now"),
        ("command:\n\t", "a command"),
        ("/opt/app/\n\t.js", "an extension"),
    ] {
        assert_eq!(extension_source_name(path), name, "{path:?}");
    }
    for path in [
        format!("/opt/app/{}.js", "n".repeat(500)),
        format!("command:{}", "c".repeat(500)),
    ] {
        let name = extension_source_name(&path);
        assert!(name.chars().count() <= MAX_SOURCE_NAME_CHARACTERS + 1);
        assert!(name.ends_with('\u{2026}'), "{name}");
        assert!(!name.contains(char::is_whitespace));
    }
}

#[test]
fn a_reason_is_cut_by_characters_never_through_one() {
    let reason = extension_error_reason_under(
        &format!("{}{}", "x".repeat(238), "\u{1f600}".repeat(3)),
        HOME,
    );
    assert_eq!(reason.chars().count(), MAX_REASON_CHARACTERS);
    assert_eq!(reason.chars().last(), Some('\u{2026}'));
}

#[test]
fn an_empty_message_still_names_a_reason() {
    assert!(!extension_error_reason_under("  \n  ", HOME).is_empty());
}

#[test]
fn the_debug_log_path_shortens_only_under_the_home_directory() {
    assert_eq!(
        display_path_under("/home/u/.maho/agent/maho-debug.log", "/home/u"),
        "~/.maho/agent/maho-debug.log"
    );
    assert_eq!(
        display_path_under("C:\\Users\\me\\agent\\maho-debug.log", "C:\\Users\\me"),
        "~\\agent\\maho-debug.log"
    );
    assert_eq!(
        display_path_under("/home/user2/maho-debug.log", "/home/u"),
        "/home/user2/maho-debug.log"
    );
    assert_eq!(display_path_under("/var/log/x.log", ""), "/var/log/x.log");
}

#[test]
fn the_debug_log_entry_keeps_the_stack_the_notice_leaves_out() {
    let mut raw = failure(
        "/opt/app/flaky-ext.js",
        "context",
        "could not read cache.json",
    );
    raw.stack = Some("Error: could not read cache.json\n    at read (flaky-ext.js:1:1)".to_owned());
    let (header, body) = debug_log_entry(&raw);
    assert!(header.contains("flaky-ext"));
    assert!(header.contains("context"));
    assert!(header.contains("/opt/app/flaky-ext.js"));
    assert_eq!(Some(body.as_str()), raw.stack.as_deref());

    raw.stack = Some("    at read (flaky-ext.js:1:1)".to_owned());
    let (_, body) = debug_log_entry(&raw);
    assert_eq!(
        body,
        "could not read cache.json\n    at read (flaky-ext.js:1:1)"
    );

    raw.stack = None;
    let (_, body) = debug_log_entry(&raw);
    assert_eq!(body, "could not read cache.json");
}

#[test]
fn the_rpc_notice_record_has_camel_case_keys_and_never_a_stack() {
    let coded = describe_extension_error(&coded_failure(), Some(LOG)).to_json();
    assert_eq!(
        coded,
        json!({
            "kind": "user",
            "source": "omo",
            "title": "Cannot start.",
            "detail": "Restart it.",
            "code": "COMPUTER_LAUNCH_CONTEXT_REQUIRED",
        })
    );
    let mut uncoded = coded_failure();
    uncoded.user_facing = None;
    let record = describe_extension_error(&uncoded, Some(LOG)).to_json();
    assert_eq!(record["kind"], "unexpected");
    assert_eq!(record["logPath"], LOG);
    assert!(!record.to_string().contains("finish"));
}
