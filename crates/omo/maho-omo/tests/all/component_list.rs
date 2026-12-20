//! Port of `omo-senpi/src/extension/component-list.ts`: the ordered registration list.

use crate::support::{FakeComponent, manual_runtime_options, new_api};
use maho_ext_api::Extension;
use maho_omo::{
    OmoComponentOptions, OmoExtension, OmoSenpiComponent, RecordingLogger, omo_component_names,
    omo_components, try_omo_components,
};

fn options() -> OmoComponentOptions {
    let dir = std::env::temp_dir();
    OmoComponentOptions::default()
        .with_skills_root(dir.join("omo-skills"))
        .with_state_dir(dir.join("omo-state"))
}

fn slot(name: &'static str) -> OmoSenpiComponent {
    OmoSenpiComponent::new(
        name,
        Box::new(FakeComponent::new(move |api| {
            api.register_command(
                name,
                Some("slot".to_owned()),
                None,
                std::sync::Arc::new(|_, _| Box::pin(async { Ok(()) })),
            );
        })),
    )
}

#[test]
fn the_registration_order_is_the_full_upstream_list() {
    for facts_read_only_bootstrap in [false, true] {
        let mut options = options();
        options.facts_read_only_bootstrap = facts_read_only_bootstrap;
        let components = omo_components(slot("task"), slot("memory"), &options);
        let names: Vec<&str> = components.iter().map(|component| component.name).collect();
        assert_eq!(names, omo_component_names());
        assert_eq!(names.len(), 35);
        assert!(!names.contains(&"native-badge"));
        assert_eq!(names[6], "onboarding-scan");
        assert_eq!(names[7], "side-panel");
        assert_eq!(names[12], "ulw-loop");
        assert_eq!(names[13], "js-kernel-guard");
        assert_eq!(names[14], "question-gates");
        assert_eq!(names[15], "claim-receipt");
        assert_eq!(names[16], "git-master");
        assert_eq!(names[17], "github-cli-reminder");
        assert_eq!(names[21], "builtin-mcps");
        assert_eq!(names[22], "x-search");
        assert_eq!(names[23], "computer-use");
        assert_eq!(names[24], "feedback");
        assert_eq!(names[25], "browser-bridge");
        assert_eq!(names[26], "desktop-toolkit");
        assert_eq!(names[27], "claude-code");
        assert_eq!(names[28], "lsp");
        assert_eq!(names[29], "task");
        assert_eq!(names[30], "thread");
        assert_eq!(names[31], "memory");
        assert_eq!(names[32], "gateway");
        assert_eq!(names[33], "config-watch");
        assert_eq!(names[34], "remote");
        // index.test.ts: the production list registers the guard once (#14023).
        assert_eq!(
            names
                .iter()
                .filter(|name| **name == "js-kernel-guard")
                .count(),
            1
        );
    }
}

#[test]
fn a_missing_slot_is_an_explicit_error_not_a_short_list() {
    assert_eq!(
        try_omo_components(None, None, &options())
            .expect_err("both missing")
            .names,
        vec!["task", "memory"]
    );
    assert_eq!(
        try_omo_components(Some(slot("task")), None, &options())
            .expect_err("memory missing")
            .names,
        vec!["memory"]
    );
    assert!(try_omo_components(Some(slot("task")), Some(slot("memory")), &options()).is_ok());
}

/// Regression: the production list used to bind onboarding's failure log to
/// `maho_core::config::get_agent_dir()`, the process-global agent dir, so a composition mounted
/// with an injected agent dir wrote failures to the wrong place (the real home in tests).
#[test]
fn an_injected_agent_dir_receives_onboarding_registration_failures() {
    let dir = tempfile::tempdir().expect("isolated agent dir");
    let agent_dir = dir.path().join("custom-agent");
    let options = OmoComponentOptions {
        skills_root: dir.path().join("omo-skills"),
        agent_dir: agent_dir.clone(),
        state_dir: dir.path().join("omo-state"),
        env: std::collections::BTreeMap::new(),
        facts_read_only_bootstrap: false,
        thread_host: Default::default(),
    };
    let onboarding = omo_components(slot("task"), slot("memory"), &options)
        .into_iter()
        .find(|component| component.name == "onboarding")
        .expect("the onboarding component is in the list");
    let provisioning = maho_omo::ProvisioningOptions {
        env: Some(std::sync::Arc::new(|name: &str| {
            (name == "PYTHONPYCACHEPREFIX").then(|| "/unused".to_owned())
        })),
        ..Default::default()
    };
    let extension = OmoExtension::with_options(
        vec![onboarding],
        manual_runtime_options(std::sync::Arc::new(RecordingLogger::new())),
        provisioning,
    );
    let mut api = new_api();
    // given the composition registered once on this api
    extension.register(&mut api);
    assert!(!agent_dir.join("logs").join("session.log").exists());
    // when it registers again, its onboarding RPC handlers are refused as duplicates
    extension.register(&mut api);
    // then the injected agent dir receives the record
    let text = std::fs::read_to_string(agent_dir.join("logs").join("session.log"))
        .expect("the injected agent dir received the onboarding failure record");
    let record: serde_json::Value =
        serde_json::from_str(text.lines().next().expect("one line")).expect("record is json");
    assert_eq!(record["level"], "warn");
    assert_eq!(record["event"], "onboarding");
    assert_eq!(record["action"], "register");
    assert!(
        record["error"]
            .as_str()
            .is_some_and(|error| error.contains("already registered"))
    );
}

#[test]
fn every_registered_component_has_a_distinct_name() {
    let components = omo_components(slot("task"), slot("memory"), &options());

    let mut names: Vec<&str> = components.iter().map(|component| component.name).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), 35);
}

/// `documented-commands.test.ts` case 3: bare skills must be rewritten before other input handlers.
#[test]
fn skill_commands_precede_every_input_handler_component() {
    let components = omo_components(slot("task"), slot("memory"), &options());
    let names: Vec<&str> = components.iter().map(|component| component.name).collect();
    let skill_commands = names
        .iter()
        .position(|name| *name == "skill-commands")
        .expect("skill-commands is registered");
    for handler in [
        "telemetry",
        "ultrawork",
        "skill-pointers",
        "ulw-execute-continuation",
        "ulw-loop",
        "fallback-architect",
        "task",
        "memory",
    ] {
        let index = names
            .iter()
            .position(|name| *name == handler)
            .unwrap_or_else(|| panic!("{handler} is registered"));
        assert!(
            skill_commands < index,
            "skill-commands must precede the {handler} input handler"
        );
    }
}

pub(crate) fn the_registered_loop_component_never_reports_itself_inactive() {
    // Pinned omo-senpi ulw-loop runs in-process: with no toolkit CLI on the host the registered
    // component still runs and never reports itself inactive through the shared runtime logger.
    let loop_options = OmoComponentOptions {
        skills_root: std::env::temp_dir().join("omo-skills"),
        agent_dir: std::env::temp_dir().join("omo-agent"),
        state_dir: std::env::temp_dir().join("omo-state"),
        env: std::collections::BTreeMap::new(),
        facts_read_only_bootstrap: false,
        thread_host: Default::default(),
    };
    let loop_component = omo_components(slot("task"), slot("memory"), &loop_options)
        .into_iter()
        .find(|component| component.name == "ulw-loop")
        .expect("the ulw-loop component is in the list");
    let recording = std::sync::Arc::new(RecordingLogger::new());
    let extension = OmoExtension::with_options(
        vec![loop_component],
        manual_runtime_options(recording.clone()),
        Default::default(),
    );

    extension.register(&mut new_api());

    assert!(
        !recording
            .entries()
            .iter()
            .any(|entry| entry.message.contains("ulw-loop inactive")),
        "the in-process loop never reports itself inactive: {:?}",
        recording.entries()
    );
}
