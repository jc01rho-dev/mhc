//! senpi#7084: `/stop all` and the `stop_session` tool.
use maho_cli::cli::stop_extension::{STOP_USAGE, StopExtension, format_stop_report};
use maho_ext_api::{Extension, ExtensionApi, LoadedExtension, SessionStopReport};

fn api() -> ExtensionApi {
    let loaded = LoadedExtension::new(
        "<builtin:stop>",
        std::env::temp_dir(),
        maho_ext_api::SourceInfo {
            path: "<builtin:stop>".into(),
            source: "inline".into(),
            ..Default::default()
        },
    );
    let mut api = ExtensionApi::new(
        loaded,
        maho_ext_api::ExtensionSessionProfile::default(),
        maho_ext_api::EventBus::default(),
        maho_ext_api::ExtensionRuntime::default(),
    );
    StopExtension.register(&mut api);
    api
}

#[test]
fn the_stop_command_and_tool_are_registered() {
    let api = api();
    assert!(
        api.registered
            .commands
            .iter()
            .any(|command| command.name == "stop"),
        "commands: {:?}",
        api.registered
            .commands
            .iter()
            .map(|c| &c.name)
            .collect::<Vec<_>>()
    );
    assert!(
        api.registered
            .tools
            .iter()
            .any(|tool| tool.definition.name == "stop_session"),
        "tools: {:?}",
        api.registered
            .tools
            .iter()
            .map(|t| &t.definition.name)
            .collect::<Vec<_>>()
    );
}

#[test]
fn anything_other_than_all_is_usage() {
    assert!(STOP_USAGE.contains("/stop all"));
}

#[test]
fn the_report_names_what_each_owner_stopped_and_what_failed() {
    let report = SessionStopReport {
        owners: vec![
            maho_ext_api::SessionStopOwnerReport {
                owner: "<builtin:goal>".into(),
                stopped: vec!["goal".into()],
                failed: Vec::new(),
            },
            maho_ext_api::SessionStopOwnerReport {
                owner: "terminal".into(),
                stopped: vec!["2 file monitor(s)".into(), "1 background shell(s)".into()],
                failed: Vec::new(),
            },
            maho_ext_api::SessionStopOwnerReport {
                owner: "tasks".into(),
                stopped: Vec::new(),
                failed: vec!["child 9 did not exit".into()],
            },
        ],
    };
    let text = format_stop_report(&report);
    assert!(text.starts_with("Stopped 3 item(s):"), "{text}");
    // A builtin owner is named by its short id, an extension file by its file name.
    assert!(text.contains("- goal:"), "{text}");
    assert!(text.contains("- terminal:"), "{text}");
    assert!(text.contains("Could not stop 1 item(s):"), "{text}");
    assert!(text.contains("- tasks: child 9 did not exit"), "{text}");
}

#[test]
fn an_empty_stop_says_nothing_was_running() {
    let text = format_stop_report(&SessionStopReport::default());
    assert_eq!(text, "Stopped: nothing was running.");
}

#[test]
fn a_long_label_is_shortened_to_the_report_width() {
    let long = "x".repeat(200);
    let report = SessionStopReport {
        owners: vec![maho_ext_api::SessionStopOwnerReport {
            owner: "tasks".into(),
            stopped: vec![long],
            failed: Vec::new(),
        }],
    };
    let text = format_stop_report(&report);
    let line = text.lines().nth(1).expect("owner line");
    assert!(
        line.len() < 90,
        "a 200-char label must be shortened: {line}"
    );
    assert!(line.ends_with("...\""), "{line}");
}
