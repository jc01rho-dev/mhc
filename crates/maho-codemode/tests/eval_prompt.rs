use maho_codemode::{
    config::settings::Languages,
    prompt::eval_prompt::{EvalEmphasisStyle, eval_emphasis_style, is_gpt_code_mode_model},
    prompt::eval_prompt::{EvalPromptOptions, build_eval_prompt},
};

#[test]
fn model_dialect_selection_preserves_family_boundaries() {
    for (model, expected) in [
        (None, EvalEmphasisStyle::Default),
        (Some("gpt-6"), EvalEmphasisStyle::Gpt),
        (Some("provider/GPT.6"), EvalEmphasisStyle::Gpt),
        (Some("claude-sonnet"), EvalEmphasisStyle::Claude),
        (Some("provider@glm5"), EvalEmphasisStyle::Claude),
        (Some("kimi-k2"), EvalEmphasisStyle::Kimi),
        (Some("openai/o3"), EvalEmphasisStyle::Codex),
        (Some("chatgpt-5"), EvalEmphasisStyle::Codex),
        (Some("notgpt-6"), EvalEmphasisStyle::Default),
        (Some("o3 invalid"), EvalEmphasisStyle::Default),
    ] {
        assert_eq!(eval_emphasis_style(model), expected);
    }
    assert!(is_gpt_code_mode_model(Some("openai/gpt-6")));
    assert!(!is_gpt_code_mode_model(Some("openai/chatgpt-6")));
}

#[test]
fn disabled_languages_are_rejected() {
    let disabled = Languages { js: false };
    assert!(build_eval_prompt(&disabled, &EvalPromptOptions::default()).is_err());
    let options = EvalPromptOptions {
        js_runtime: js_runtime("bun", "1.4.5"),
        js_cells: maho_codemode::config::feature_settings::JsCellsSettings {
            typescript: true,
            scope: true,
        },
        ..Default::default()
    };
    assert!(build_eval_prompt(&disabled, &options).is_err());
}

#[test]
fn every_enabled_language_combination_resolves_template_tags() {
    for enabled in [true] {
        let enabled = Languages { js: enabled };
        for model in ["unknown", "claude-sonnet", "gpt-6", "codex-6", "kimi-k2"] {
            for spawns in [false, true] {
                let options = EvalPromptOptions {
                    model_id: Some(model.into()),
                    spawns,
                    monitor: true,
                    ..Default::default()
                };
                let prompt = build_eval_prompt(&enabled, &options).unwrap();
                assert!(!prompt.description.contains("{{"));
                assert!(!prompt.description.contains("}}"));
                assert_eq!(prompt.prompt_guidelines.len(), 2);
            }
        }
    }
}

fn all_languages() -> Languages {
    Languages { js: true }
}

#[test]
fn monitor_guidance_appears_only_when_monitor_is_registered() {
    for model in ["unknown", "claude-sonnet", "gpt-6", "codex-6", "kimi-k2"] {
        let without = build_eval_prompt(
            &all_languages(),
            &EvalPromptOptions {
                model_id: Some(model.into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!without.description.contains("tool.monitor"), "{model}");
        let with = build_eval_prompt(
            &all_languages(),
            &EvalPromptOptions {
                model_id: Some(model.into()),
                monitor: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            with.description
                .contains("tool.monitor({ command, filter })"),
            "{model}"
        );
    }
}

#[test]
fn dialect_blocks_follow_model_family() {
    let claude = build_eval_prompt(
        &all_languages(),
        &EvalPromptOptions {
            model_id: Some("claude-sonnet".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(claude.description.contains("<eval_first_batching>"));
    let gpt = build_eval_prompt(
        &all_languages(),
        &EvalPromptOptions {
            model_id: Some("gpt-6".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(gpt.description.contains("<gpt_eval_dialect>"));
    assert!(!gpt.description.contains("<eval_first_batching>"));
}

#[test]
fn output_helper_and_spawn_default_agent_require_spawns() {
    let plain = build_eval_prompt(&all_languages(), &EvalPromptOptions::default()).unwrap();
    assert!(!plain.description.contains("output(*ids"));
    let spawning = build_eval_prompt(
        &all_languages(),
        &EvalPromptOptions {
            spawns: true,
            spawn_default_agent: Some("sisyphus".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(spawning.description.contains("output(*ids"));
    assert!(
        spawning
            .description
            .contains("agent(prompt, agent?=\"sisyphus\"")
    );
}

#[test]
fn language_line_offers_only_javascript() {
    let prompt = build_eval_prompt(&all_languages(), &EvalPromptOptions::default()).unwrap();
    assert!(
        prompt
            .description
            .contains("`language`: `\"js\"` persistent JavaScript VM.")
    );
    assert!(!prompt.description.contains("Python"));
    assert!(!prompt.description.contains("Ruby"));
    assert!(!prompt.description.contains("Julia"));
}

fn js_runtime(name: &str, version: &str) -> Option<maho_codemode::tool::types::EvalRuntimeInfo> {
    Some(maho_codemode::tool::types::EvalRuntimeInfo {
        name: name.into(),
        version: version.into(),
        path: None,
        isolation: None,
    })
}

#[test]
fn bun_skill_pointer_appears_only_for_bun_with_an_active_skill() {
    // senpi#8032: the bun runtime line points at the active skill; node and skill-less bun do not.
    let bun_skill_path = "/skills/bun-1-4/SKILL.md";
    let render = |runtime, skill: Option<&str>| {
        build_eval_prompt(
            &all_languages(),
            &EvalPromptOptions {
                js_runtime: runtime,
                bun_skill_path: skill.map(str::to_owned),
                ..Default::default()
            },
        )
        .unwrap()
        .description
    };
    let bun_with_skill = render(js_runtime("bun", "1.4.0"), Some(bun_skill_path));
    let bun_without_skill = render(js_runtime("bun", "1.3.9"), None);
    let node = render(js_runtime("node", "24.0.0"), Some(bun_skill_path));

    assert!(bun_with_skill.contains(bun_skill_path));
    assert!(!bun_without_skill.contains(bun_skill_path));
    assert!(!node.contains(bun_skill_path));
}

/// senpi#7381 prompt.test.ts: TypeScript cells and `scope()` are documented only under `jsCells`, `scope()` only on a
/// Bun kernel, and an unset profile leaves no trace.
#[test]
fn js_cells_are_documented_only_when_enabled() {
    let render = |runtime: &str, typescript: bool, scope: bool| {
        let options = EvalPromptOptions {
            js_runtime: js_runtime(runtime, "1.4.5"),
            js_cells: maho_codemode::config::feature_settings::JsCellsSettings {
                typescript,
                scope,
            },
            ..Default::default()
        };
        build_eval_prompt(&all_languages(), &options)
            .unwrap()
            .description
    };
    let off = render("bun", false, false);
    assert!(
        !off.contains("TypeScript") && !off.contains("scope()"),
        "{off}"
    );
    let typescript = render("bun", true, false);
    assert!(typescript.contains("TypeScript") && !typescript.contains("scope()"));
    let scope = render("bun", false, true);
    assert!(!scope.contains("TypeScript") && scope.contains("scope() → AsyncDisposableStack"));
    let node = render("node", true, true);
    assert!(node.contains("TypeScript") && !node.contains("scope()"));
}
