use crate::support;

use maho_ext_api::*;
use maho_omo_skill_pointers::*;
use std::path::Path;
use support::*;

fn write_skill(skills_root: &Path, name: &str) {
    let dir = skills_root.join(name);
    std::fs::create_dir_all(&dir).expect("skill dir");
    std::fs::write(dir.join("SKILL.md"), format!("---\nname: {name}\n---\n")).expect("skill file");
}

fn skill_command(name: &str, owner_path: &Path) -> SlashCommandInfo {
    SlashCommandInfo {
        name: format!("skill:{name}"),
        description: None,
        argument_hint: None,
        source_info: Some(SourceInfo {
            path: owner_path.to_string_lossy().into_owned(),
            source: "skill".to_owned(),
            ..Default::default()
        }),
    }
}

fn message_text(message: &CustomMessage) -> String {
    match &message.content[0] {
        ToolContent::Text { text, .. } => text.clone(),
        _ => panic!("expected text content"),
    }
}

#[tokio::test]
async fn keeps_pointer_bytes_stable_across_install_roots_and_selects_the_bundled_file_on_shadowing()
{
    let dir = tempfile::tempdir().expect("temp");
    let mut outputs: Vec<Vec<(String, String)>> = Vec::new();
    for install in ["one", "two"] {
        let root = dir.path().join(install);
        std::fs::create_dir_all(&root).expect("install root");
        for name in ["ulw-research", "ulw-plan", "browser", "ultimate-browsing"] {
            write_skill(&root, name);
        }
        let harness = setup_harness(&format!("{}/", root.display()));
        let _ = dispatch_input(
            &harness,
            "ulw research",
            InputSource::Interactive,
            None,
            "test-session",
        )
        .await;
        let messages = harness.actions.messages.lock().expect("messages lock");
        outputs.push(
            messages
                .iter()
                .map(|message| (message.custom_type.clone(), message_text(message)))
                .collect(),
        );
    }
    assert_eq!(outputs[0], outputs[1]);
    assert!(!outputs[0].is_empty());
    assert!(
        outputs[0]
            .iter()
            .any(|(_, content)| content.contains("the built-in `ulw-research` skill"))
    );

    let root = dir.path().join("two");
    let project_path = dir.path().join("project").join("ulw-plan").join("SKILL.md");
    let harness = setup_harness(&format!("{}/", root.display()));
    harness
        .api
        .runtime
        .bind_session_actions(std::sync::Arc::new(TestSessionActions {
            commands: vec![skill_command("ulw-plan", &project_path)],
        }));
    let _ = dispatch_input(
        &harness,
        "what is ulw-plan?",
        InputSource::Interactive,
        None,
        "test-session",
    )
    .await;
    let messages = harness.actions.messages.lock().expect("messages lock");
    let content = message_text(&messages[0]);
    let bundled_path = std::path::Path::new(&format!("{}/", root.display()))
        .join("ulw-plan")
        .join("SKILL.md")
        .to_string_lossy()
        .into_owned();
    let project_path = project_path.to_string_lossy().into_owned();
    assert!(content.contains(&bundled_path), "{content}");
    assert!(!content.contains(&project_path), "{content}");
}

#[tokio::test]
async fn does_not_expose_the_install_root_in_conditional_binding_or_companion_messages() {
    let root = tempfile::tempdir().expect("temp");
    let skills = root.path().join("skills");
    for name in ["ulw-plan", "ulw-research", "browser", "ultimate-browsing"] {
        write_skill(&skills, name);
    }
    let skills_root = format!("{}/", skills.display());
    let cases: [(&str, &[&str]); 3] = [
        ("what is ulw-plan?", &["ulw-plan"]),
        (
            "run ulw-research to compare",
            &["ulw-research", "browser", "ultimate-browsing"],
        ),
        (
            "ulw research",
            &["ulw-research", "browser", "ultimate-browsing"],
        ),
    ];
    for (text, expected) in cases {
        let harness = setup_harness(&skills_root);
        let _ = dispatch_input(
            &harness,
            text,
            InputSource::Interactive,
            None,
            "test-session",
        )
        .await;
        let messages = harness.actions.messages.lock().expect("messages lock");
        assert!(!messages.is_empty(), "{text}");
        for message in messages.iter() {
            let content = message_text(message);
            assert!(
                !content.contains(&skills_root),
                "{text} must not expose the install root: {content}"
            );
        }
        for name in expected {
            let reference = format!("the built-in `{name}` skill");
            assert!(
                messages
                    .iter()
                    .any(|message| message_text(message).contains(&reference)),
                "{text} must name {reference}"
            );
        }
    }
}

#[tokio::test]
async fn given_a_disabled_skill_when_dispatched_then_the_pointer_names_the_bundled_file() {
    let root = tempfile::tempdir().expect("temp");
    let skills = root.path().join("skills");
    for name in ["ulw-plan", "ulw-research", "browser", "ultimate-browsing"] {
        write_skill(&skills, name);
    }
    let home = tempfile::tempdir().expect("temp home");
    std::fs::create_dir_all(home.path().join(".omo")).expect("config dir");
    std::fs::write(
        home.path().join(".omo/omo.jsonc"),
        "{\"disabled_skills\":[\"ulw-plan\"]}",
    )
    .expect("config");
    let harness = setup_harness_with_home(&format!("{}/", skills.display()), home.path());
    let _ = dispatch_input(
        &harness,
        "what is ulw-plan?",
        InputSource::Interactive,
        None,
        "test-session",
    )
    .await;
    let messages = harness.actions.messages.lock().expect("messages lock");
    let content = message_text(&messages[0]);
    let bundled = std::path::Path::new(&format!("{}/", skills.display()))
        .join("ulw-plan")
        .join("SKILL.md")
        .to_string_lossy()
        .into_owned();
    assert!(content.contains(&bundled), "{content}");
    assert!(
        !content.contains("the built-in `ulw-plan` skill"),
        "{content}"
    );
}

#[test]
fn given_the_keyword_table_when_given_ulw_plan_trigger_spellings_then_ulw_plan_matches() {
    let triggers = [
        "ulw plan",
        "ulw-plan",
        "ulwplan",
        "ULW PLAN",
        "Ulw-Plan",
        "go ulw plan the migration",
    ];
    for text in triggers {
        let matched = matched_skill_pointer_names(text);
        assert_eq!(matched, vec!["ulw-plan"], "trigger '{text}' failed");
    }
}

#[test]
fn given_the_keyword_table_when_given_ulw_loop_trigger_spellings_then_ulw_loop_matches() {
    let triggers = [
        "ulw loop",
        "ulw-loop",
        "ulwloop",
        "ULW LOOP",
        "ulw  loop",
        "go ulw loop",
    ];
    for text in triggers {
        let matched = matched_skill_pointer_names(text);
        assert_eq!(matched, vec!["ulw-loop"], "trigger '{text}' failed");
    }
}

#[test]
fn given_the_keyword_table_when_given_ulw_research_trigger_spellings_then_ulw_research_matches() {
    let triggers = [
        "ulw research",
        "ulw-research",
        "ulwresearch",
        "ULW RESEARCH",
    ];
    for text in triggers {
        let matched = matched_skill_pointer_names(text);
        assert_eq!(matched, vec!["ulw-research"], "trigger '{text}' failed");
    }
}

#[test]
fn given_the_keyword_table_when_keywords_overlap_then_every_mentioned_skill_matches_in_table_order()
{
    let cases = [
        ("mass ulw loop", vec!["ulw-loop"]),
        ("mass ulw research", vec!["ulw-research"]),
        ("mass ulw plan it out", vec!["ulw-plan"]),
        (
            "ulw loop then ulw research",
            vec!["ulw-loop", "ulw-research"],
        ),
        (
            "ulw research first, ulw loop second",
            vec!["ulw-loop", "ulw-research"],
        ),
        (
            "make pr work until gets merged go ulw loop",
            vec!["ulw-loop"],
        ),
    ];
    for (text, expected) in cases {
        let matched = matched_skill_pointer_names(text);
        assert_eq!(matched, expected, "case '{text}' failed");
    }
}

#[test]
fn given_the_keyword_table_when_given_near_miss_spellings_then_nothing_matches() {
    let misses = [
        "ulw",
        "ultrawork",
        "mass ulw",
        "mass-ulw",
        "mulw",
        "meth",
        "the mass of ulw",
        "ulw massive",
        "ulwmassive",
        "simulw",
        "mulwark",
        "method",
        "methods",
        "methane",
        "promethean",
        "amethyst",
        "ulw-looper",
        "ulwloops go brr",
        "ulw planning session",
        "loop ulw",
        "research ulw",
        "kulw loop of yarn",
        "just loop it",
    ];
    for text in misses {
        let matched = matched_skill_pointer_names(text);
        let empty: Vec<&str> = Vec::new();
        assert_eq!(matched, empty, "near-miss '{text}' should not match");
    }
}

#[tokio::test]
async fn given_a_matching_interactive_prompt_when_a_skill_is_requested_then_one_hidden_conditional_pointer_is_injected()
 {
    let harness = setup_harness("/skills/");
    let result = dispatch_input(
        &harness,
        "ulw-loop ship the docs refresh",
        InputSource::Interactive,
        None,
        "test-session",
    )
    .await;
    expect_pointer_injections(
        &harness,
        &result,
        &[ExpectedPointer {
            custom_type: ULW_LOOP_CUSTOM_TYPE,
            skill_name: "ulw-loop",
        }],
    );
    assert!(injected_content(&harness, ULW_LOOP_CUSTOM_TYPE).ends_with("</omo-ulw-loop-pointer>"));
}

#[tokio::test]
async fn given_mass_ulw_wording_when_it_is_submitted_then_no_pointer_is_injected() {
    let harness = setup_harness("/skills/");
    let result = dispatch_input(
        &harness,
        "mass ulw ship the docs refresh",
        InputSource::Interactive,
        None,
        "test-session",
    )
    .await;
    expect_no_injection(&harness, &result);
}

#[tokio::test]
async fn given_a_matching_interactive_prompt_when_ulw_plan_is_mentioned_then_the_plan_pointer_is_injected()
 {
    let harness = setup_harness("/skills/");
    let result = dispatch_input(
        &harness,
        "go ulw plan the migration",
        InputSource::Interactive,
        None,
        "test-session",
    )
    .await;

    expect_pointer_injections(
        &harness,
        &result,
        &[ExpectedPointer {
            custom_type: ULW_PLAN_CUSTOM_TYPE,
            skill_name: "ulw-plan",
        }],
    );
}

#[tokio::test]
async fn given_a_matching_interactive_prompt_when_research_is_mentioned_then_the_research_pointer_and_its_browsing_companion_are_injected()
 {
    let harness = setup_harness("/skills/");
    let result = dispatch_input(
        &harness,
        "ulw research the gateway options",
        InputSource::Interactive,
        None,
        "test-session",
    )
    .await;

    expect_pointer_injections(
        &harness,
        &result,
        &[
            ExpectedPointer {
                custom_type: ULW_RESEARCH_CUSTOM_TYPE,
                skill_name: "ulw-research",
            },
            ExpectedPointer {
                custom_type: BROWSER_CUSTOM_TYPE,
                skill_name: "browser",
            },
            ExpectedPointer {
                custom_type: ULTIMATE_BROWSING_CUSTOM_TYPE,
                skill_name: "ultimate-browsing",
            },
        ],
    );
}

#[test]
fn given_unicode_adjacency_when_non_ascii_chars_border_keyword_then_ascii_word_boundaries_match() {
    // In JavaScript RegExp, \b is defined strictly on ASCII [0-9A-Za-z_].
    // Non-ASCII Unicode characters (Korean, CJK, etc.) count as non-word chars,
    // so borders between Unicode characters and ASCII keywords match \b.
    let cases = [
        ("한ulw-loop", vec!["ulw-loop"]),
        ("ulw-loop한", vec!["ulw-loop"]),
        ("한ulw-loop한", vec!["ulw-loop"]),
        ("실행ulw-loop시작", vec!["ulw-loop"]),
        ("テストulw-plan", vec!["ulw-plan"]),
        ("한ulw-research", vec!["ulw-research"]),
    ];
    for (text, expected) in cases {
        let matched = matched_skill_pointer_names(text);
        assert_eq!(matched, expected, "Unicode adjacency case '{text}' failed");
    }
}
