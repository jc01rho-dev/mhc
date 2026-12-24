mod support;

use maho_ext_api::{
    EventBus, EventKind, EventResult, Extension, ExtensionApi, ExtensionContext, ExtensionEvent,
    ExtensionRuntime, ExtensionSessionProfile, JsonValue, LoadedExtension, SourceInfo, ToolContent,
    ToolResultEvent,
};
use maho_omo_github_cli_reminder::{
    GithubCliReminderComponent, GithubCliReminderComponentOptions, line_runs_gh, tool_call_runs_gh,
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

fn command_input(command: &str) -> JsonValue {
    JsonValue::Object(
        [("command".to_owned(), JsonValue::String(command.into()))]
            .into_iter()
            .collect(),
    )
}

fn bash_result(command: &str) -> ExtensionEvent {
    tool_result("bash", command_input(command))
}

fn bash_result_with_id(command: &str, tool_call_id: &str) -> ExtensionEvent {
    let ExtensionEvent::ToolResult(mut event) = bash_result(command) else {
        unreachable!("bash_result builds a tool result");
    };
    event.tool_call_id = tool_call_id.into();
    ExtensionEvent::ToolResult(event)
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
    let content = transformed.content.as_ref().expect("content");
    assert_eq!(content.len(), 2);
    assert_eq!(content[0], ToolContent::text("ok"));
    let Some(ToolContent::Text { text, .. }) = content.last() else {
        panic!("expected a text reminder");
    };
    assert!(text.contains("client.pr.view({ repo, number })"), "{text}");
    assert!(text.contains("/tmp/skills/github/scripts/sdk.ts"), "{text}");
    assert!(text.contains("gh pr view"), "{text}");
    assert!(!text.contains("<subcommand>"), "{text}");
    // The transform carries only the content: the details, the error flag and the usage stay as
    // they were.
    assert!(transformed.details.is_none());
    assert!(transformed.is_error.is_none());
}

#[tokio::test]
async fn an_eval_cell_that_shells_out_to_gh_gets_the_reminder() {
    let api = with_enabled(true);
    let mut event = eval_result("await tool.bash({ command: \"cd x && gh api user\" })");
    let text = appended_text(&dispatch(&api, &mut event).await).expect("reminder");
    assert!(text.contains("client.api.rest({ path })"), "{text}");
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
async fn an_eval_cell_that_only_fetches_a_token_with_gh_auth_token_gets_nothing() {
    let api = with_enabled(true);
    let mut event =
        eval_result("const tok = (await Bun.$`gh auth token --user B`.quiet().text()).trim()");
    assert!(matches!(
        dispatch(&api, &mut event).await,
        EventResult::None
    ));
}

#[tokio::test]
async fn bash_and_powershell_calls_that_run_gh_auth_token_get_nothing() {
    let api = with_enabled(true);
    let mut bash = bash_result("gh auth token --user B");
    let mut powershell = tool_result("powershell", command_input("gh auth token --user B"));
    assert!(matches!(dispatch(&api, &mut bash).await, EventResult::None));
    assert!(matches!(
        dispatch(&api, &mut powershell).await,
        EventResult::None
    ));
}

#[tokio::test]
async fn a_gh_only_call_earlier_in_the_run_leaves_the_next_reminder_intact() {
    let api = with_enabled(true);
    let mut only = bash_result("gh auth token --user B");
    assert!(matches!(dispatch(&api, &mut only).await, EventResult::None));

    let mut view = bash_result("gh pr view 1");
    let text = appended_text(&dispatch(&api, &mut view).await).expect("reminder");
    assert!(text.contains("client.pr.view({ repo, number })"), "{text}");
}

#[tokio::test]
async fn repeated_typed_gh_calls_get_a_reminder_each_time() {
    let api = with_enabled(true);
    for _ in 0..6 {
        let mut event = bash_result("gh pr view 1");
        let text = appended_text(&dispatch(&api, &mut event).await).expect("reminder");
        assert!(text.contains("client.pr.view({ repo, number })"), "{text}");
    }
}

#[tokio::test]
async fn another_session_gets_its_own_reminder() {
    let api = with_enabled(true);
    let mut first = bash_result("gh pr view 1");
    assert!(appended_text(&dispatch_in_session(&api, &mut first, "s1").await).is_some());

    let mut other = bash_result("gh pr view 1");
    let text = appended_text(&dispatch_in_session(&api, &mut other, "s2").await).expect("reminder");
    assert!(text.contains("client.pr.view({ repo, number })"), "{text}");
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
    let text =
        appended_text(&dispatch_with_skills(&api, &mut event, skills).await).expect("reminder");
    assert!(text.contains("client.pr.view({ repo, number })"), "{text}");
}

#[tokio::test]
async fn a_skill_with_a_relative_source_path_gets_no_reminder() {
    let api = with_enabled(true);
    let mut skill = support::listed_skill("github");
    skill.source_info.path = "skills/github/SKILL.md".into();
    let mut event = bash_result("gh pr view 12");
    assert!(matches!(
        dispatch_with_skills(&api, &mut event, vec![skill]).await,
        EventResult::None
    ));
}

#[tokio::test]
async fn a_non_shell_tool_result_appends_nothing() {
    let api = with_enabled(true);
    let mut event = tool_result("read", command_input("gh pr view"));
    assert!(matches!(
        dispatch(&api, &mut event).await,
        EventResult::None
    ));
}

#[tokio::test]
async fn a_reminder_preserves_the_original_output_and_follows_it() {
    let api = with_enabled(true);
    let original = [
        ToolContent::text("line 1\nline 2"),
        ToolContent::text("bytes: <>&"),
    ];
    let ExtensionEvent::ToolResult(mut event) = bash_result("gh pr view 1") else {
        unreachable!("bash_result builds a tool result");
    };
    event.content = original.to_vec();
    let result = dispatch(&api, &mut ExtensionEvent::ToolResult(event)).await;
    let EventResult::ToolResult(transformed) = &result else {
        panic!("expected a tool_result transform");
    };
    let content = transformed.content.as_ref().expect("content");
    assert_eq!(&content[..original.len()], &original[..]);
    let Some(ToolContent::Text { text, .. }) = content.last() else {
        panic!("expected a text reminder");
    };
    assert!(text.contains("client.pr.view({ repo, number })"), "{text}");
}

#[test]
fn the_component_registers_no_gh_pre_execution_hook() {
    let api = with_enabled(true);
    assert!(!api.registered.handlers.contains_key(&EventKind::ToolCall));
}

#[tokio::test]
async fn mapped_gh_commands_name_their_typed_operation() {
    let api = with_enabled(true);
    for (command, operation) in [
        ("gh pr view 1", "client.pr.view"),
        ("gh pr create", "client.pr.create"),
        ("gh pr merge 1", "client.pr.merge"),
        ("gh pr checks 1", "client.pr.checks"),
        ("gh issue view 1", "client.issue.view"),
        ("gh run view 1", "client.run.view"),
    ] {
        let mut event = bash_result(command);
        let text = appended_text(&dispatch(&api, &mut event).await).expect("reminder");
        assert!(
            text.contains(operation),
            "{command}: expected {operation} in {text}"
        );
    }
}

#[tokio::test]
async fn the_reminder_lines_keep_the_wrapper_tags_on_their_own_lines() {
    let api = with_enabled(true);
    let mut event = bash_result("gh pr view 5");
    let text = appended_text(&dispatch(&api, &mut event).await).expect("reminder");
    let lines: Vec<&str> = text.split('\n').collect();
    assert_eq!(lines.first().copied(), Some("<system-reminder>"));
    assert_eq!(lines.last().copied(), Some("</system-reminder>"));
    assert!(
        lines
            .iter()
            .any(|line| line.contains("client.pr.view({ repo, number })")),
        "{text}"
    );
}

#[tokio::test]
async fn words_that_only_contain_gh_get_nothing() {
    let api = with_enabled(true);
    let mut ghost = bash_result("ghost pr view 1");
    let mut dashed = bash_result("gh-foo pr view 1");
    assert!(matches!(
        dispatch(&api, &mut ghost).await,
        EventResult::None
    ));
    assert!(matches!(
        dispatch(&api, &mut dashed).await,
        EventResult::None
    ));
}

#[tokio::test]
async fn gh_exe_shell_keyword_prefix_and_repo_command_name_the_real_operation() {
    let api = with_enabled(true);
    for (command, expected) in [
        ("gh.exe pr view 1", "client.pr.view({ repo, number })"),
        (
            "if gh pr view 5; then echo done; fi",
            "client.pr.view({ repo, number })",
        ),
        ("gh repo view o/n", "client.repo.view({ repo })"),
        ("gh api repos/o/n/pulls", "client.api.rest({ path })"),
    ] {
        let mut event = bash_result(command);
        let text = appended_text(&dispatch(&api, &mut event).await).expect("reminder");
        assert!(
            text.contains(expected),
            "{command}: expected {expected} in {text}"
        );
    }
}

#[tokio::test]
async fn a_gh_group_without_a_mapped_verb_keeps_the_import_and_offers_no_typed_call() {
    let api = with_enabled(true);
    let mut event = bash_result("gh pr status");
    let text = appended_text(&dispatch(&api, &mut event).await).expect("reminder");
    assert!(text.contains("/tmp/skills/github/scripts/sdk.ts"), "{text}");
    assert!(!text.contains("client."), "{text}");
}

#[tokio::test]
async fn a_gh_call_inside_an_eval_cell_skips_the_inner_result_and_reminds_the_cell() {
    let api = with_enabled(true);
    let mut inner = bash_result_with_id("gh pr view 5", "codemode-1f0c");
    assert!(matches!(
        dispatch(&api, &mut inner).await,
        EventResult::None
    ));

    let mut outer =
        eval_result("const r = await tool.bash({ command: \"gh pr view 5\" }); print(r.text)");
    let text = appended_text(&dispatch(&api, &mut outer).await).expect("reminder");
    assert!(text.contains("client.pr.view({ repo, number })"), "{text}");
}

#[tokio::test]
async fn a_later_gh_call_with_a_typed_operation_is_named() {
    let api = with_enabled(true);
    for command in [
        "gh auth status && gh pr view 1",
        "gh --version && gh pr view 1",
        "gh pr status && gh pr view 1",
    ] {
        let mut event = bash_result(command);
        let text = appended_text(&dispatch(&api, &mut event).await).expect("reminder");
        assert!(
            text.contains("client.pr.view({ repo, number })"),
            "{command}: {text}"
        );
    }

    let mut cell = eval_result(
        "await tool.bash({ command: \"gh auth status\" }); await tool.bash({ command: \"gh pr view 1\" })",
    );
    let text = appended_text(&dispatch(&api, &mut cell).await).expect("reminder");
    assert!(text.contains("client.pr.view({ repo, number })"), "{text}");
}

#[tokio::test]
async fn flag_values_are_not_read_as_command_words() {
    let api = with_enabled(true);
    for (command, operation) in [
        (
            "gh api graphql -f query='query{viewer{login}}'",
            "client.api.graphql({ query, variables })",
        ),
        (
            "gh api -X POST graphql",
            "client.api.graphql({ query, variables })",
        ),
        (
            "gh api -f query=x graphql",
            "client.api.graphql({ query, variables })",
        ),
        (
            "gh api --hostname ghe.example.com graphql",
            "client.api.graphql({ query, variables })",
        ),
        ("gh pr -R o/r view 1", "client.pr.view({ repo, number })"),
        (
            "gh pr --repo=o/r view 1",
            "client.pr.view({ repo, number })",
        ),
        (
            "gh --repo o/r pr view 1",
            "client.pr.view({ repo, number })",
        ),
    ] {
        let mut event = bash_result(command);
        let text = appended_text(&dispatch(&api, &mut event).await).expect("reminder");
        assert!(
            text.contains(operation),
            "{command}: expected {operation} in {text}"
        );
    }
}

#[tokio::test]
async fn a_deliberate_token_or_a_non_sdk_group_appends_nothing() {
    let api = with_enabled(true);
    for command in [
        "GH_TOKEN=t gh pr view 1",
        "GH_TOKEN=t bash -lc 'gh pr view 1'",
        "bash -lc 'GITHUB_TOKEN=t gh pr view 1'",
        "gh auth status",
        "gh codespace list",
    ] {
        let mut event = bash_result(command);
        assert!(
            matches!(dispatch(&api, &mut event).await, EventResult::None),
            "{command}"
        );
    }
}

#[tokio::test]
async fn settings_are_read_only_for_a_call_with_guidance() {
    let loads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = std::sync::Arc::clone(&loads);
    let api = registered(GithubCliReminderComponent::with_load_enabled(
        std::sync::Arc::new(move |_| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            true
        }),
    ));

    for command in ["echo \"gh\"", "gh auth token", "gh auth status"] {
        let mut event = bash_result(command);
        assert!(matches!(
            dispatch(&api, &mut event).await,
            EventResult::None
        ));
    }
    assert_eq!(loads.load(std::sync::atomic::Ordering::SeqCst), 0);

    let mut event = bash_result("gh pr view 1");
    assert!(appended_text(&dispatch(&api, &mut event).await).is_some());
    assert_eq!(loads.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_absolute_skill_path_of_any_platform_yields_an_escaped_import() {
    let api = with_enabled(true);
    for (path, import) in [
        (
            r"C:\Users\u\skills\github\SKILL.md",
            r#"await import("C:\\Users\\u\\skills\\github/scripts/sdk.ts")"#,
        ),
        (
            "D:/mhc/skills/github/SKILL.md",
            r#"await import("D:/mhc/skills/github/scripts/sdk.ts")"#,
        ),
        (
            r"\\host\share\skills\github\SKILL.md",
            r#"await import("\\\\host\\share\\skills\\github/scripts/sdk.ts")"#,
        ),
        (
            r#"/tmp/a"b/skills/github/SKILL.md"#,
            r#"await import("/tmp/a\"b/skills/github/scripts/sdk.ts")"#,
        ),
    ] {
        let mut skill = support::listed_skill("github");
        skill.source_info.path = path.into();
        let mut event = bash_result("gh pr view 12");
        let text = appended_text(&dispatch_with_skills(&api, &mut event, vec![skill]).await)
            .expect("reminder");
        assert!(text.contains(import), "{path}: {text}");
    }
}

#[tokio::test]
async fn a_drive_relative_skill_path_gets_no_reminder() {
    let api = with_enabled(true);
    let mut skill = support::listed_skill("github");
    skill.source_info.path = r"C:skills\github\SKILL.md".into();
    let mut event = bash_result("gh pr view 12");
    assert!(matches!(
        dispatch_with_skills(&api, &mut event, vec![skill]).await,
        EventResult::None
    ));
}

#[tokio::test]
async fn every_emitted_reminder_is_ascii() {
    let api = with_enabled(true);
    for command in [
        "gh pr view 1",
        "gh pr create",
        "gh run view 1",
        "gh issue view 1",
    ] {
        let mut event = bash_result(command);
        let text = appended_text(&dispatch(&api, &mut event).await).expect("reminder");
        assert!(text.is_ascii(), "{text}");
    }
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
    let command = command_input("gh pr view");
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
        "bash -lc 'gh pr checks 3'",
        "/opt/homebrew/bin/gh issue list",
        "echo $(gh pr view --json number)",
        "gh auth status",
        "gh auth token --user B && gh repo fork o/n",
        "gh codespace list",
        "gh release view v1",
        "if gh pr view 5; then echo done; fi",
    ] {
        assert!(line_runs_gh(line), "{line}");
    }
}

#[test]
fn gh_only_command_lines_are_not_detected() {
    for line in [
        "gh auth token --user B",
        "export GH_TOKEN=$(gh auth token --user B)",
        "gh auth login --hostname github.com",
        "gh auth switch -u B",
        "gh auth setup-git",
        "gh config set editor vim",
        "gh extension install o/gh-x",
        "gh repo set-default o/r",
        "gh codespace ssh -c cs-1",
        "gh attestation verify a.tgz --owner o",
        "gh release verify v1",
        "gh release verify-asset v1 a.tgz",
        "gh.exe auth token",
        "GH_TOKEN=token gh pr view 1",
        "GITHUB_TOKEN=token gh issue list",
        "GH_TOKEN=x timeout 30 gh run watch 5",
        "gh release -R o/r verify v1",
        "gh auth --hostname ghe.example.com token",
    ] {
        assert!(!line_runs_gh(line), "{line}");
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
        // Only the unquoted `bash -c` script spells the skill path.
        "bash -c 'cd ~/.omo/skills/'github'/scripts && gh pr view 1'",
    ] {
        assert!(!line_runs_gh(line), "{line}");
    }
}
