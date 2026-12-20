use maho_core::dynamic_prompt::{PromptSurface, build::BuildDynamicSystemPromptOptions};
use maho_ext_prompt_preset::{
    deepseek_v4_1_flash_rules::deepseek_v41_flash_rules,
    gpt_6_2_rules::gpt62_rules,
    gpt_6_3_rules::{GPT63_SECTIONS, Gpt63Rule, gpt63_rules},
    matchers::has_gpt6_astra_signal,
    presets::{ModelMetadata, ResolvedPromptPreset, resolve_preset},
    settings::PromptPresetName,
};
use regex::Regex;
use std::collections::HashMap;

const SURFACES: [PromptSurface; 3] = [
    PromptSurface::Terminal,
    PromptSurface::App,
    PromptSurface::Chat,
];

/// `createModel`: the display name is the id, as upstream's fixture sets it.
fn model<'a>(id: &'a str, provider: &'a str) -> ModelMetadata<'a> {
    ModelMetadata {
        id,
        provider,
        name: Some(id),
        prompt_preset: None,
    }
}

fn resolve_auto(metadata: ModelMetadata<'_>) -> Option<PromptPresetName> {
    resolve_preset(
        metadata,
        PromptPresetName::Auto,
        BuildDynamicSystemPromptOptions::default(),
    )
    .map(|preset| preset.name)
}

fn tool_bound_rules() -> Vec<Gpt63Rule> {
    gpt63_rules()
        .into_iter()
        .filter(|rule| !rule.requires_tool.is_empty())
        .collect()
}

fn session_tools() -> Vec<&'static str> {
    let mut tools = vec!["read", "apply_patch", "todo", "request_user_input"];
    for rule in tool_bound_rules() {
        tools.extend_from_slice(rule.requires_tool);
    }
    tools
}

fn resolve_forced(
    preset: PromptPresetName,
    selected_tools: &[&str],
    surface: PromptSurface,
) -> ResolvedPromptPreset {
    resolve_preset(
        model(preset.as_str(), "openai"),
        preset,
        BuildDynamicSystemPromptOptions {
            cwd: "/repo".into(),
            selected_tools: selected_tools
                .iter()
                .map(|tool| (*tool).to_owned())
                .collect(),
            tool_snippets: HashMap::from([("read".to_owned(), "READ_SNIPPET".to_owned())]),
            prompt_guidelines: vec!["GUIDELINE_SENTINEL".to_owned()],
            surface,
            ..Default::default()
        },
    )
    .unwrap_or_else(|| panic!("expected {} to resolve", preset.as_str()))
}

fn render(selected_tools: &[&str], surface: PromptSurface) -> String {
    resolve_forced(PromptPresetName::Gpt63, selected_tools, surface).prompt
}

fn sections_of(prompt: &str) -> Vec<(String, String)> {
    prompt
        .split("\n## ")
        .skip(1)
        .filter_map(|part| {
            let (head, body) = part.split_once('\n')?;
            Some((head.trim().to_owned(), body.to_owned()))
        })
        .collect()
}

// senpi#8563: GPT-6.3 Astra resolves to its own preset ahead of the 6.2 and GPT-6 family signals; the
// other 6.3 tiers keep the family preset.
#[test]
fn resolves_provider_id_to_gpt_6_3() {
    // Upstream's cases also name the model's `api`, which `ModelMetadata` does not carry.
    for (id, provider) in [
        ("gpt-6.3-astra", "openai"),
        ("gpt-6.3-astra-fast", "chatgpt-subscription"),
        ("openai/gpt-6.3-astra", "openrouter"),
        ("openai/gpt-6.3-astra-fast", "vercel-ai-gateway"),
        ("openai-gpt-63-astra", "venice"),
        ("GPT-6.3-Astra", "custom"),
    ] {
        assert_eq!(
            resolve_auto(model(id, provider)),
            Some(PromptPresetName::Gpt63),
            "{provider}/{id}"
        );
    }
}

#[test]
fn resolves_the_display_name_gpt_6_3_astra_when_the_id_carries_no_family() {
    let display_named = ModelMetadata {
        name: Some("GPT-6.3 Astra"),
        ..model("default-model", "custom")
    };
    assert_eq!(resolve_auto(display_named), Some(PromptPresetName::Gpt63));
}

#[test]
fn keeps_id_on_preset() {
    for (id, preset) in [
        ("gpt-6.3-sol", PromptPresetName::Gpt6Astra),
        ("gpt-6.3-luna-fast", PromptPresetName::Gpt6Astra),
        ("gpt-6.2-astra", PromptPresetName::Gpt62),
        ("gpt-6.33-astra", PromptPresetName::Gpt6Astra),
    ] {
        assert_eq!(resolve_auto(model(id, "openai")), Some(preset), "{id}");
    }
}

#[test]
fn keeps_the_goal_continuations_astra_signal() {
    for id in ["gpt-6.3-astra", "gpt-6.3-astra-fast"] {
        assert!(has_gpt6_astra_signal(id), "{id}");
    }
}

// senpi#8563: the core is the preset's own rule table, rendered once per rule under the section that owns it.
#[test]
fn renders_each_rule_of_each_surface_once_under_its_own_section() {
    let tools = session_tools();
    for surface in SURFACES {
        let prompt = render(&tools, surface);
        let sections = sections_of(&prompt);
        let bodies: HashMap<&str, &str> = sections
            .iter()
            .map(|(head, body)| (head.as_str(), body.as_str()))
            .collect();
        for rule in gpt63_rules() {
            let expected =
                usize::from(rule.surfaces.is_empty() || rule.surfaces.contains(&surface));
            assert_eq!(
                prompt.matches(rule.directive.as_str()).count(),
                expected,
                "{} on {surface:?}",
                rule.id
            );
            assert_eq!(
                bodies
                    .get(rule.section)
                    .map_or(0, |body| body.matches(rule.directive.as_str()).count()),
                expected,
                "{} in {} on {surface:?}",
                rule.id,
                rule.section
            );
        }
        let headings: Vec<&str> = sections.iter().map(|(head, _)| head.as_str()).collect();
        let mut expected_headings: Vec<&str> = GPT63_SECTIONS.to_vec();
        expected_headings.push("Tool Guidelines");
        assert_eq!(headings, expected_headings, "{surface:?}");
    }
}

#[test]
fn renders_a_tool_bound_rule_for_any_one_of_its_tools_and_drops_it_without_them() {
    let tool_bound = tool_bound_rules();
    assert!(!tool_bound.is_empty());
    let unbound = render(&["read", "apply_patch"], PromptSurface::Terminal);
    for rule in &tool_bound {
        assert_eq!(
            unbound.matches(rule.directive.as_str()).count(),
            0,
            "{} without its tools",
            rule.id
        );
        for tool in rule.requires_tool {
            assert_eq!(
                render(&["read", tool], PromptSurface::Terminal)
                    .matches(rule.directive.as_str())
                    .count(),
                1,
                "{} with {tool}",
                rule.id
            );
        }
    }
}

#[test]
fn renders_the_same_core_with_or_without_the_task_tool() {
    assert!(
        !tool_bound_rules()
            .iter()
            .any(|rule| rule.requires_tool.contains(&"task"))
    );
    let tools = session_tools();
    let mut with_task = tools.clone();
    with_task.push("task");
    assert_eq!(
        render(&with_task, PromptSurface::Terminal),
        render(&tools, PromptSurface::Terminal)
    );
}

#[test]
fn keeps_the_guidelines_and_renders_no_tool_list() {
    let sections: HashMap<String, String> =
        sections_of(&render(&session_tools(), PromptSurface::Terminal))
            .into_iter()
            .collect();
    assert!(sections["Tool Guidelines"].contains("GUIDELINE_SENTINEL"));
    assert!(!sections.contains_key("Available Tools"));
    for body in sections.values() {
        assert!(!body.contains("READ_SNIPPET"));
    }
}

// The emphasis budget of this core: no bold, no capitalized emphasis, and "Never" only for the
// invariants (the limits and the refusal rule).
#[test]
fn spends_no_emphasis_outside_the_limits_and_the_refusal_rule() {
    let emphasis =
        Regex::new(r"\*\*|\b[A-Z]{3,}\b|\p{Extended_Pictographic}").expect("emphasis pattern");
    let never = Regex::new(r"\bNever\b").expect("never pattern");
    for rule in gpt63_rules() {
        assert!(!emphasis.is_match(&rule.directive), "{}", rule.id);
        let invariant = rule.section == "Limits" || rule.id == "refusal-is-final";
        assert_eq!(never.is_match(&rule.directive), invariant, "{}", rule.id);
    }
}

// senpi#8563: a rule-table preset reports the ids it rendered, so a host can ask whether the core states a
// rule (such as `refusal-is-final`) without comparing its text.
#[test]
fn each_rule_table_preset_reports_exactly_the_rules_its_prompt_renders() {
    let session_tools = session_tools();
    for (preset, rules) in [
        (PromptPresetName::Gpt63, gpt63_rules()),
        (PromptPresetName::Gpt62, gpt62_rules()),
        (
            PromptPresetName::DeepseekV41Flash,
            deepseek_v41_flash_rules(),
        ),
    ] {
        for surface in SURFACES {
            for tools in [vec!["read"], session_tools.clone()] {
                let resolved = resolve_forced(preset, &tools, surface);
                let rendered: Vec<&str> = rules
                    .iter()
                    .filter(|rule| resolved.prompt.contains(rule.directive.as_str()))
                    .map(|rule| rule.id)
                    .collect();
                let context = format!("{} {surface:?} {}", preset.as_str(), tools.join(","));
                let ids = resolved
                    .rendered_rule_ids
                    .unwrap_or_else(|| panic!("{context} reports no rule ids"));
                assert_eq!(ids, rendered, "{context}");
                assert!(ids.contains(&"refusal-is-final"), "{context}");
            }
        }
    }
}

#[test]
fn reports_no_rule_ids_for_a_preset_without_a_rule_table() {
    let resolved = resolve_preset(
        model("gpt-6-astra", "openai"),
        PromptPresetName::Auto,
        BuildDynamicSystemPromptOptions::default(),
    )
    .expect("gpt-6-astra resolves");
    assert!(resolved.rendered_rule_ids.is_none());
}

/// `render` of upstream's prompt-presets-app-surface suite, with the gpt-6.3 preset forced.
fn render_app_surface(surface: PromptSurface) -> String {
    resolve_preset(
        ModelMetadata {
            id: "unmatched-model",
            provider: "test",
            name: None,
            prompt_preset: None,
        },
        PromptPresetName::Gpt63,
        BuildDynamicSystemPromptOptions {
            cwd: "/repo".into(),
            selected_tools: [
                "read",
                "bash",
                "edit",
                "write",
                "grep",
                "eval",
                "todo",
                "monitor",
                "task",
                "ask_user_question",
            ]
            .iter()
            .map(|tool| (*tool).to_owned())
            .collect(),
            tool_snippets: HashMap::from([(
                "eval".to_owned(),
                "Run one persistent code cell.".to_owned(),
            )]),
            surface,
            ..Default::default()
        },
    )
    .expect("gpt-6.3 renders")
    .prompt
}

fn handoff_template() -> [Regex; 4] {
    [r"Ask: \[", "For you:", r"Now: \[", "(?i)handoff block"]
        .map(|pattern| Regex::new(pattern).expect("handoff template pattern"))
}

fn handoff_slot() -> Regex {
    Regex::new("For you|You need").expect("handoff slot pattern")
}

// The gpt-6.3 rows of upstream's prompt-presets-app-surface suite, where gpt-6.3 joined BLOCKLESS_PRESETS: its
// core defines no handoff block on any surface.
#[test]
fn gpt_6_3_on_the_chat_surface_asks_for_no_handoff_block_while_app_keeps_it() {
    let chat = render_app_surface(PromptSurface::Chat);
    for pattern in handoff_template() {
        assert!(!pattern.is_match(&chat), "chat matches {pattern}");
    }
    assert!(!handoff_slot().is_match(&chat));
    // A blockless preset keeps no handoff slot on the app surface either.
    assert!(!handoff_slot().is_match(&render_app_surface(PromptSurface::App)));
}

#[test]
fn gpt_6_3_asks_for_no_handoff_block_on_the_terminal_surface_either() {
    let terminal = render_app_surface(PromptSurface::Terminal);
    for pattern in handoff_template() {
        assert!(!pattern.is_match(&terminal), "terminal matches {pattern}");
    }
    assert!(!handoff_slot().is_match(&terminal));
}
