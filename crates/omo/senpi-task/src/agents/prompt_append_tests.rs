use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use pretty_assertions::assert_eq;
use serde_json::json;

use super::*;
use crate::host::fake::{model, registry};

struct Fixture {
    _root: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
}

fn fixture() -> Fixture {
    let root = tempfile::Builder::new()
        .prefix("senpi-prompt-append-")
        .tempdir()
        .expect("tempdir");
    let home = root.path().join("home");
    let project = root.path().join("project");
    fs::create_dir_all(&home).expect("home");
    fs::create_dir_all(&project).expect("project");
    Fixture {
        _root: root,
        home,
        project,
    }
}

fn write_text(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, content).expect("write");
}

fn slashed(path: &str) -> String {
    path.replace('\\', "/")
}

fn load(fixture: &Fixture, env: &[(&str, &str)]) -> LoadAgentsResult {
    load_agents_with_registry(
        &LoadAgentsOptions {
            env: Some(
                env.iter()
                    .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
                    .collect(),
            ),
            home_dir: Some(fixture.home.to_string_lossy().into_owned()),
            project_dir: Some(fixture.project.to_string_lossy().into_owned()),
        },
        &AgentRegistry::new(),
    )
}

fn prompt_append_diagnostics(result: &LoadAgentsResult) -> Vec<&AgentLoaderDiagnostic> {
    result
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.kind == AgentLoaderDiagnosticKind::PromptAppend)
        .collect()
}

fn resolve_in(fixture: &Fixture, value: &str, scope: PromptAppendScope) -> PromptAppendResolution {
    let env = BTreeMap::new();
    resolve_prompt_append(
        value,
        &PromptAppendRoots {
            project_dir: &fixture.project,
            home_dir: &fixture.home,
            env: &env,
            scope,
        },
    )
}

fn failure(reason: PromptAppendFailureReason, target: PathBuf) -> PromptAppendResolution {
    PromptAppendResolution::Failed {
        reason,
        target_path: Some(target),
    }
}

fn instructions(agents: &[(String, AgentDefinition)]) -> Option<String> {
    let models = registry(vec![model("openai", "gpt-6-luna-fast")]);
    let models: &dyn crate::host::SenpiModelRegistry = &models;
    match resolve_agent(
        "explore",
        agents,
        Some(models),
        &ResolveAgentOptions::default(),
    ) {
        AgentResolutionResult::Resolved(resolved) => resolved.persona.instructions,
        other => panic!("expected a resolved agent, got {other:?}"),
    }
}

// ---- agents/resolve-agent.test.ts (prompt_append) ----

#[test]
fn mapped_literal_prompt_append_lands_after_the_prompt() {
    let agents = map_omo_config_agents(&json!({ "agents": { "explore": {
        "prompt": "Inspect the codebase",
        "prompt_append": "Prefer the smallest correct change.",
    } } }));
    assert_eq!(
        instructions(&agents).as_deref(),
        Some("Inspect the codebase\nPrefer the smallest correct change.")
    );
}

#[test]
fn prompt_append_without_a_prompt_forces_no_instructions() {
    let agents = map_omo_config_agents(
        &json!({ "agents": { "explore": { "prompt_append": "Prefer the smallest correct change." } } }),
    );
    assert_eq!(instructions(&agents), None);
}

#[test]
fn unresolved_file_reference_is_never_appended_as_literal_text() {
    let config = json!({ "agents": { "explore": {
        "prompt": "Inspect the codebase",
        "prompt_append": "file://./append.md",
    } } });
    assert_eq!(map_omo_config_agents(&config)[0].1.prompt_append, None);
    let appends = BTreeMap::from([("explore".to_string(), "Read the diff first.".to_string())]);
    let agents = map_omo_config_agents_with_appends(&config, &appends);
    assert_eq!(
        instructions(&agents).as_deref(),
        Some("Inspect the codebase\nRead the diff first.")
    );
}

// ---- agents/loader.test.ts (prompt_append) ----

#[test]
fn project_file_reference_resolves_to_the_file_content() {
    let fixture = fixture();
    write_text(
        &fixture.project.join("append.md"),
        "Resolved append content",
    );
    write_text(
        &fixture.project.join(".omo/omo.json"),
        r#"{"agents":{"finder":{"prompt_append":"file://./append.md"}}}"#,
    );
    let result = load(&fixture, &[]);
    assert_eq!(
        result
            .agent("finder")
            .and_then(|agent| agent.prompt_append.as_deref()),
        Some("Resolved append content")
    );
    assert!(prompt_append_diagnostics(&result).is_empty());
}

#[test]
fn project_file_reference_into_user_omo_is_rejected_and_keeps_the_base_persona() {
    let fixture = fixture();
    write_text(&fixture.home.join(".omo/notes.md"), "user-only content");
    let config_path = fixture.project.join(".omo/omo.json");
    write_text(
        &config_path,
        r#"{"agents":{"finder":{"prompt":"Find.","prompt_append":"file://~/.omo/notes.md"}}}"#,
    );
    let result = load(&fixture, &[]);
    let finder = result.agent("finder").expect("finder");
    assert_eq!(finder.prompt_append, None);
    assert_eq!(finder.prompt.as_deref(), Some("Find."));
    let diagnostics = prompt_append_diagnostics(&result);
    assert_eq!(diagnostics.len(), 1);
    assert!(
        diagnostics[0]
            .message
            .contains("resolved outside the allowed roots")
    );
    assert_eq!(
        slashed(&diagnostics[0].path),
        slashed(&config_path.to_string_lossy())
    );
}

#[test]
fn user_file_reference_into_user_omo_resolves() {
    let fixture = fixture();
    write_text(
        &fixture.home.join(".omo/prompts/finder.md"),
        "user prompt content",
    );
    write_text(
        &fixture.home.join(".omo/omo.jsonc"),
        r#"{"agents":{"finder":{"prompt_append":"file://~/.omo/prompts/finder.md"}}}"#,
    );
    let result = load(&fixture, &[]);
    assert_eq!(
        result
            .agent("finder")
            .and_then(|agent| agent.prompt_append.as_deref()),
        Some("user prompt content")
    );
}

#[test]
fn user_file_reference_to_engine_state_is_rejected_in_every_layout() {
    let fixture = fixture();
    let flat = fixture.home.join(".omo");
    write_text(&flat.join("settings.json"), "{}");
    write_text(&flat.join("auth.json"), "synthetic engine state");
    write_text(&flat.join("sessions/s.jsonl"), "synthetic transcript");
    write_text(&flat.join("agent/models.json"), "synthetic engine state");
    write_text(
        &flat.join("custom-agent/auth.json"),
        "synthetic engine state",
    );
    write_text(&flat.join("prompts/explore.md"), "Read first.");
    write_text(
        &flat.join("omo.jsonc"),
        &json!({ "agents": {
            "explore": { "prompt": "Explore.", "prompt_append": "file://~/.omo/prompts/explore.md" },
            "oracle": { "prompt": "Advise.", "prompt_append": "file://~/.omo/auth.json" },
            "librarian": { "prompt": "Look up.", "prompt_append": "file://~/.omo/sessions/s.jsonl" },
            "nested": { "prompt": "Nest.", "prompt_append": "file://~/.omo/agent/models.json" },
            "scout": { "prompt": "Scout.", "prompt_append": "file://~/.omo/custom-agent/auth.json" },
        } })
        .to_string(),
    );
    let custom = flat.join("custom-agent").to_string_lossy().into_owned();
    let result = load(&fixture, &[("OMO_CODING_AGENT_DIR", custom.as_str())]);
    assert_eq!(
        result
            .agent("explore")
            .and_then(|agent| agent.prompt_append.as_deref()),
        Some("Read first.")
    );
    for name in ["oracle", "librarian", "nested", "scout"] {
        assert_eq!(
            result.agent(name).expect(name).prompt_append,
            None,
            "{name}"
        );
    }
    let diagnostics = prompt_append_diagnostics(&result);
    assert_eq!(diagnostics.len(), 4);
    assert!(diagnostics.iter().all(|diagnostic| {
        diagnostic
            .message
            .contains("resolved outside the allowed roots")
    }));
}

#[test]
fn missing_file_is_reported_and_the_agent_still_loads() {
    let fixture = fixture();
    write_text(
        &fixture.project.join(".omo/omo.json"),
        r#"{"agents":{"finder":{"prompt_append":"file://./missing.md"}}}"#,
    );
    let result = load(&fixture, &[]);
    let diagnostics = prompt_append_diagnostics(&result);
    assert_eq!(diagnostics.len(), 1);
    let message = &diagnostics[0].message;
    assert!(
        message.starts_with(
            "agents.finder.prompt_append could not be resolved (file does not exist: "
        )
    );
    assert!(message.ends_with("): file://./missing.md"));
    let finder = result.agent("finder").expect("finder");
    assert_eq!(finder.prompt_append, None);
}

#[test]
fn unreadable_path_is_reported_and_other_agents_load() {
    let fixture = fixture();
    fs::create_dir_all(fixture.project.join("append.md")).expect("directory");
    write_text(
        &fixture.project.join(".omo/omo.json"),
        r#"{"agents":{"finder":{"prompt_append":"file://./append.md"},"scout":{"prompt":"Scout the repo."}}}"#,
    );
    let result = load(&fixture, &[]);
    let diagnostics = prompt_append_diagnostics(&result);
    assert_eq!(diagnostics.len(), 1);
    assert!(diagnostics[0].message.contains("file could not be read"));
    assert_eq!(result.agent("finder").expect("finder").prompt_append, None);
    assert_eq!(
        result
            .agent("scout")
            .and_then(|agent| agent.prompt.as_deref()),
        Some("Scout the repo.")
    );
}

// ---- agents/prompt-append.test.ts ----

#[test]
fn literal_text_is_returned_unchanged() {
    let fixture = fixture();
    let value = "Prefer the smallest correct change.";
    assert_eq!(
        resolve_in(&fixture, value, PromptAppendScope::User),
        PromptAppendResolution::Resolved(value.to_string())
    );
}

#[test]
fn absolute_and_home_relative_references_resolve_inside_their_roots() {
    let fixture = fixture();
    write_text(&fixture.project.join("relative.md"), "relative-content");
    write_text(
        &fixture.home.join(".omo/prompts/persona.md"),
        "home-content",
    );
    let absolute = format!(
        "file://{}",
        fixture.project.join("relative.md").to_string_lossy()
    );
    assert_eq!(
        resolve_in(&fixture, &absolute, PromptAppendScope::Project),
        PromptAppendResolution::Resolved("relative-content".to_string())
    );
    assert_eq!(
        resolve_in(
            &fixture,
            "file://~/.omo/prompts/persona.md",
            PromptAppendScope::User
        ),
        PromptAppendResolution::Resolved("home-content".to_string())
    );
    assert_eq!(
        resolve_in(
            &fixture,
            "file://~/.omo/prompts/persona.md",
            PromptAppendScope::Project
        ),
        failure(
            PromptAppendFailureReason::PathRejected,
            fixture.home.join(".omo").join("prompts").join("persona.md")
        )
    );
}

#[test]
fn reference_outside_every_root_is_rejected() {
    let fixture = fixture();
    let outside = fixture.project.parent().expect("root").join("outside.md");
    write_text(&outside, "outside-content");
    let value = format!("file://{}", outside.to_string_lossy());
    assert_eq!(
        resolve_in(&fixture, &value, PromptAppendScope::User),
        failure(PromptAppendFailureReason::PathRejected, outside)
    );
    assert_eq!(
        resolve_in(&fixture, "file://./../outside.md", PromptAppendScope::User),
        failure(
            PromptAppendFailureReason::PathRejected,
            fixture.project.parent().expect("root").join("outside.md")
        )
    );
}

#[test]
fn invalid_percent_encoding_is_a_malformed_uri() {
    let fixture = fixture();
    assert_eq!(
        resolve_in(&fixture, "file://bad%ZZ", PromptAppendScope::User),
        PromptAppendResolution::Failed {
            reason: PromptAppendFailureReason::MalformedUri,
            target_path: None,
        }
    );
}

#[test]
fn file_larger_than_the_limit_is_too_large() {
    let fixture = fixture();
    let large = fixture.project.join("large.md");
    let size = usize::try_from(PROMPT_APPEND_MAX_BYTES).expect("limit") + 1;
    write_text(&large, &"x".repeat(size));
    assert_eq!(
        resolve_in(&fixture, "file://./large.md", PromptAppendScope::User),
        failure(PromptAppendFailureReason::TooLarge, large)
    );
}

#[cfg(unix)]
#[test]
fn project_symlink_to_an_outside_file_is_rejected() {
    let fixture = fixture();
    let outside = fixture
        .project
        .parent()
        .expect("root")
        .join("outside-secret.txt");
    write_text(&outside, "PRIVATE KEY");
    std::os::unix::fs::symlink(&outside, fixture.project.join("append.md")).expect("symlink");
    assert_eq!(
        resolve_in(&fixture, "file://./append.md", PromptAppendScope::User),
        failure(
            PromptAppendFailureReason::PathRejected,
            fixture.project.join("append.md")
        )
    );
}

#[cfg(unix)]
#[test]
fn fifo_is_refused_without_blocking() {
    let fixture = fixture();
    let fifo = fixture.project.join("append.fifo");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo");
    assert!(status.success());
    assert_eq!(
        resolve_in(&fixture, "file://./append.fifo", PromptAppendScope::User),
        failure(PromptAppendFailureReason::UnreadableFile, fifo)
    );
}

#[test]
fn failure_message_names_the_agent_value_and_reason() {
    assert_eq!(
        prompt_append_failure_message(
            "explore",
            "file://./missing.md",
            PromptAppendFailureReason::MissingFile,
            Some(Path::new("/tmp/project/missing.md")),
        ),
        "agents.explore.prompt_append could not be resolved (file does not exist: /tmp/project/missing.md): file://./missing.md"
    );
}

// ---- promptAppendScope ----

fn layer(scope: &'static str, config: serde_json::Value) -> omo_config_core::OmoConfigRawLayer {
    omo_config_core::OmoConfigRawLayer {
        config,
        source: omo_config_core::OmoConfigSource {
            exists: true,
            loaded: true,
            path: scope.to_string(),
            scope,
        },
    }
}

#[test]
fn scope_is_user_only_when_every_carrier_is_the_user_config() {
    let value = "file://~/.omo/prompts/persona.md";
    let user = layer(
        omo_config_core::SCOPE_USER,
        json!({ "agents": { "explore": { "prompt_append": value } } }),
    );
    let project = layer(
        omo_config_core::SCOPE_PROJECT,
        json!({ "[senpi]": { "agents": { "explore": { "prompt_append": value } } } }),
    );
    assert_eq!(
        prompt_append_scope(std::slice::from_ref(&user), "explore", value),
        PromptAppendScope::User
    );
    assert_eq!(
        prompt_append_scope(&[user, project], "explore", value),
        PromptAppendScope::Project
    );
    assert_eq!(
        prompt_append_scope(&[], "explore", value),
        PromptAppendScope::Project
    );
}
