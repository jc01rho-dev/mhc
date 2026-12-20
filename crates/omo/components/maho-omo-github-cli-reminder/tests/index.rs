mod support;

use maho_ext_api::{
    EventBus, EventKind, EventResult, Extension, ExtensionApi, ExtensionContext, ExtensionEvent,
    ExtensionRuntime, ExtensionSessionProfile, JsonValue, LoadedExtension, SourceInfo, ToolContent,
    ToolResultEvent,
};
use maho_omo_github_cli_reminder::{
    GITHUB_CLI_REMINDER, GithubCliReminderComponent, GithubCliReminderComponentOptions,
    line_runs_gh, tool_call_runs_gh,
};

fn registered(component: GithubCliReminderComponent) -> ExtensionApi {
    let mut api = ExtensionApi::new(
        LoadedExtension::new("github-cli-reminder", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    component.register(&mut api);
    api
}

fn with_enabled(enabled: bool) -> ExtensionApi {
    registered(GithubCliReminderComponent::with_load_enabled(
        std::sync::Arc::new(move |_| enabled),
    ))
}

fn tool_result(tool_name: &str, input: JsonValue) -> ExtensionEvent {
    ExtensionEvent::ToolResult(ToolResultEvent {
        tool_call_id: "tc-1".into(),
        parent_tool_call_id: None,
        tool_name: tool_name.into(),
        input,
        content: vec![ToolContent::text("ok")],
        details: None,
        is_error: false,
        usage: None,
    })
}

fn bash_result(command: &str) -> ExtensionEvent {
    tool_result(
        "bash",
        JsonValue::Object(
            [("command".to_owned(), JsonValue::String(command.into()))]
                .into_iter()
                .collect(),
        ),
    )
}

fn eval_result(code: &str) -> ExtensionEvent {
    tool_result(
        "eval",
        JsonValue::Object(
            [
                ("language".to_owned(), JsonValue::String("js".into())),
                ("code".to_owned(), JsonValue::String(code.into())),
            ]
            .into_iter()
            .collect(),
        ),
    )
}

async fn dispatch_with(
    api: &ExtensionApi,
    kind: EventKind,
    event: &mut ExtensionEvent,
    ctx: &ExtensionContext,
) -> EventResult {
    api.registered.handlers[&kind][0](event, ctx)
        .await
        .expect("test dispatch")
}

async fn dispatch(api: &ExtensionApi, event: &mut ExtensionEvent) -> EventResult {
    dispatch_with(api, EventKind::ToolResult, event, &support::context()).await
}

async fn dispatch_in_session(
    api: &ExtensionApi,
    event: &mut ExtensionEvent,
    session_id: &str,
) -> EventResult {
    let ctx = support::context_with_cwd_and_session("/tmp", session_id);
    dispatch_with(api, EventKind::ToolResult, event, &ctx).await
}

async fn dispatch_with_skills(
    api: &ExtensionApi,
    event: &mut ExtensionEvent,
    skills: Vec<maho_ext_api::Skill>,
) -> EventResult {
    let ctx = support::context_with_skills("/tmp", "session", skills);
    dispatch_with(api, EventKind::ToolResult, event, &ctx).await
}

fn appended_text(result: &EventResult) -> Option<String> {
    let EventResult::ToolResult(result) = result else {
        return None;
    };
    let content = result.content.as_ref()?;
    match content.last() {
        Some(ToolContent::Text { text, .. }) => Some(text.clone()),
        other => panic!("expected a text content block, got {other:?}"),
    }
}

#[tokio::test]
async fn a_bash_call_that_ran_gh_pr_view_gets_one_reminder_after_the_output() {
    let api = with_enabled(true);
    let mut event = bash_result("gh pr view 12");
    let result = dispatch(&api, &mut event).await;
    let EventResult::ToolResult(transformed) = &result else {
        panic!("expected a tool_result transform");
    };
    assert_eq!(
        transformed.content.as_ref().expect("content"),
        &[
            ToolContent::text("ok"),
            ToolContent::text(GITHUB_CLI_REMINDER)
        ]
    );
    // The transform carries only the content: the details, the error flag and the usage stay as
    // they were.
    assert!(transformed.details.is_none());
    assert!(transformed.is_error.is_none());
}

#[tokio::test]
async fn an_eval_cell_that_shells_out_to_gh_gets_the_reminder() {
    let api = with_enabled(true);
    let mut event = eval_result("await tool.bash({ command: \"cd x && gh api user\" })");
    assert_eq!(
        appended_text(&dispatch(&api, &mut event).await).as_deref(),
        Some(GITHUB_CLI_REMINDER)
    );
}

#[tokio::test]
async fn an_eval_cell_that_only_prints_gh_gets_nothing() {
    let api = with_enabled(true);
    let mut event = eval_result("print(\"run gh pr view yourself\")");
    assert!(matches!(
        dispatch(&api, &mut event).await,
        EventResult::None
    ));
}

#[tokio::test]
async fn a_reminded_run_gets_no_second_reminder_until_the_next_agent_run() {
    let api = with_enabled(true);
    let mut first = bash_result("gh pr view 1");
    assert!(appended_text(&dispatch(&api, &mut first).await).is_some());

    let mut second = bash_result("gh pr checks 1");
    assert!(matches!(
        dispatch(&api, &mut second).await,
        EventResult::None
    ));

    let mut agent_start = ExtensionEvent::AgentStart;
    let ctx = support::context();
    dispatch_with(&api, EventKind::AgentStart, &mut agent_start, &ctx).await;

    let mut next_run = bash_result("gh pr checks 1");
    assert_eq!(
        appended_text(&dispatch(&api, &mut next_run).await).as_deref(),
        Some(GITHUB_CLI_REMINDER)
    );
}

#[tokio::test]
async fn another_session_gets_its_own_reminder() {
    let api = with_enabled(true);
    let mut first = bash_result("gh pr view 1");
    assert!(appended_text(&dispatch_in_session(&api, &mut first, "s1").await).is_some());

    let mut other = bash_result("gh pr view 1");
    assert_eq!(
        appended_text(&dispatch_in_session(&api, &mut other, "s2").await).as_deref(),
        Some(GITHUB_CLI_REMINDER)
    );
}

#[tokio::test]
async fn a_disabled_reminder_appends_nothing() {
    let api = with_enabled(false);
    let mut event = bash_result("gh pr view 12");
    assert!(matches!(
        dispatch(&api, &mut event).await,
        EventResult::None
    ));
}

// Upstream `#given a session whose skill listing lacks github (disabled_skills, enabled_skills or
// an empty bundled root) #when gh runs #then nothing is appended`: the session listing is the one
// the prompt index, `/skill` and the `skill` tool read, so a skill config, an allow-list or a
// missing bundled root leaves `github` out of it the same way.
#[tokio::test]
async fn a_session_whose_skill_listing_lacks_github_gets_no_reminder() {
    let api = with_enabled(true);
    let mut event = bash_result("gh pr view 12");
    let skills = vec![
        support::listed_skill("git"),
        support::listed_skill("programming"),
    ];
    assert!(matches!(
        dispatch_with_skills(&api, &mut event, skills).await,
        EventResult::None
    ));
}

// Upstream `#given a host that cannot list the session's skills #when gh runs #then nothing is
// appended`: a host without `getCommands` answers no listing, which reads as not listing github.
#[tokio::test]
async fn a_host_that_cannot_list_the_sessions_skills_gets_no_reminder() {
    let api = with_enabled(true);
    let mut event = bash_result("gh pr view 12");
    assert!(matches!(
        dispatch_with_skills(&api, &mut event, Vec::new()).await,
        EventResult::None
    ));
}

// Upstream `#given github listed by a non-skill source only #when gh runs #then nothing is
// appended`: the native listing carries skills alone (a prompt or extension command named
// `skill:github` never enters it), so no other source can produce the entry that gates this.
// The mirror case — the listing holds github — still reminds:
#[tokio::test]
async fn a_skill_listing_holding_github_gets_the_reminder() {
    let api = with_enabled(true);
    let mut event = bash_result("gh pr view 12");
    let skills = vec![
        support::listed_skill("git"),
        support::listed_skill("github"),
    ];
    assert_eq!(
        appended_text(&dispatch_with_skills(&api, &mut event, skills).await).as_deref(),
        Some(GITHUB_CLI_REMINDER)
    );
}

#[tokio::test]
async fn a_non_shell_tool_result_appends_nothing() {
    let api = with_enabled(true);
    let mut event = tool_result(
        "read",
        JsonValue::Object(
            [("command".to_owned(), JsonValue::String("gh pr view".into()))]
                .into_iter()
                .collect(),
        ),
    );
    assert!(matches!(
        dispatch(&api, &mut event).await,
        EventResult::None
    ));
}

#[tokio::test]
async fn a_session_shutdown_clears_the_reminded_flag() {
    let api = with_enabled(true);
    let mut first = bash_result("gh pr view 1");
    assert!(appended_text(&dispatch(&api, &mut first).await).is_some());

    let mut shutdown = ExtensionEvent::SessionShutdown(maho_ext_api::SessionShutdownEvent {
        reason: maho_ext_api::SessionReason::Quit,
        target_session_file: None,
        signal: None,
        closed: false,
    });
    let ctx = support::context();
    dispatch_with(&api, EventKind::SessionShutdown, &mut shutdown, &ctx).await;

    let mut again = bash_result("gh pr view 1");
    assert_eq!(
        appended_text(&dispatch(&api, &mut again).await).as_deref(),
        Some(GITHUB_CLI_REMINDER)
    );
}

#[tokio::test]
async fn the_default_settings_loader_reads_the_project_config() {
    let root = tempfile::tempdir().expect("tempdir");
    let project = root.path().join("project");
    std::fs::create_dir_all(project.join(".omo")).expect("config dir");
    std::fs::write(
        project.join(".omo/omo.jsonc"),
        "{ \"github_cli_reminder\": { \"enabled\": false } }",
    )
    .expect("config");

    let home = root.path().join("home");
    let env = std::collections::BTreeMap::from([(
        "HOME".to_owned(),
        home.to_string_lossy().into_owned(),
    )]);
    let ctx = support::context_with_cwd_and_session(&project.to_string_lossy(), "s1");
    let api = registered(GithubCliReminderComponent::new(
        GithubCliReminderComponentOptions {
            load_enabled: None,
            env: Some(env),
        },
    ));
    let mut event = bash_result("gh pr view 12");
    assert!(matches!(
        dispatch_with(&api, EventKind::ToolResult, &mut event, &ctx).await,
        EventResult::None
    ));
}

#[test]
fn a_tool_call_that_cannot_carry_a_command_never_counts() {
    let command = JsonValue::Object(
        [("command".to_owned(), JsonValue::String("gh pr view".into()))]
            .into_iter()
            .collect(),
    );
    assert!(tool_call_runs_gh("powershell", &command));
    assert!(!tool_call_runs_gh("read", &command));
    assert!(!tool_call_runs_gh(
        "bash",
        &JsonValue::Object(
            [("file_path".to_owned(), JsonValue::String("x".into()))]
                .into_iter()
                .collect()
        )
    ));
}

#[test]
fn command_lines_that_run_gh_are_detected() {
    for line in [
        "gh pr view 12",
        "cd x && gh api repos/o/r/pulls",
        "echo body | gh api --input - repos/o/r/issues",
        "GH_TOKEN=x timeout 30 gh run watch 5",
        "bash -lc 'gh pr checks 3'",
        "/opt/homebrew/bin/gh issue list",
        "echo $(gh pr view --json number)",
    ] {
        assert!(line_runs_gh(line), "{line}");
    }
}

#[test]
fn command_lines_that_only_mention_gh_are_not_detected() {
    for line in [
        "ghq get github.com/o/r",
        "echo gh",
        "git commit -m \"use gh pr view\"",
        "grep -rn 'gh api' src",
        "bun ~/.omo/plugin/skills/github/scripts/cli.ts pr view 12",
        "bun ~/.omo/plugin/skills/github/scripts/cli.ts pr view 12 || gh pr view 12",
    ] {
        assert!(!line_runs_gh(line), "{line}");
    }
}
