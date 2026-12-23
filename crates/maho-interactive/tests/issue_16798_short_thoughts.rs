//! Port of senpi `packages/coding-agent/test/suite/regressions/issue-16798-short-thoughts.test.ts`.
//!
//! Sub-second reasoning keeps its body without a duration heading, and a brief thought in the
//! middle of a Markdown answer joins the text in the display only. senpi drives the live/replay
//! exploration surface; this port asserts the shared `AssistantMessageComponent` render, since
//! both surfaces there build their assistant rows through it.

use maho_interactive::components::assistant_message::AssistantMessageComponent;
use maho_interactive::components::markdown_transform::get_markdown_theme;
use maho_interactive::theme::{ColorMode, Theme};
use maho_tui::tui::Component;
use serde_json::{Value, json};

fn theme() -> Theme {
    Theme::builtin("dark", ColorMode::Color256).expect("builtin theme")
}

fn assistant_message(content: Value) -> Value {
    json!({
        "role": "assistant",
        "content": content,
        "api": "openai-responses",
        "provider": "openai",
        "model": "gpt-4o-mini",
        "usage": {
            "input": 0,
            "output": 0,
            "cacheRead": 0,
            "cacheWrite": 0,
            "totalTokens": 0,
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 }
        },
        "stopReason": "stop",
        "timestamp": 0
    })
}

fn assistant_component(message: Value, theme: &Theme) -> AssistantMessageComponent {
    AssistantMessageComponent::new(
        Some(message),
        false,
        get_markdown_theme(theme),
        "Thinking...",
        1,
        Vec::new(),
        theme.clone(),
    )
}

fn lines(component: &mut AssistantMessageComponent) -> Vec<String> {
    component
        .render(80)
        .into_iter()
        .map(|line| {
            maho_tui::utils::strip_terminal_sequences(&line)
                .trim()
                .to_owned()
        })
        .filter(|line| !line.is_empty())
        .collect()
}

#[test]
fn short_thoughts_before_tool_calls_keep_their_bodies_without_a_duration_row() {
    let theme = theme();
    let mut rendered = Vec::new();
    for (id, ended) in [("first", 5.0), ("second", 8.0)] {
        let mut message = assistant_message(json!([
            {
                "type": "thinking",
                "thinking": format!("Check {id}"),
                "startedAt": 0,
                "endedAt": ended
            },
            { "type": "toolCall", "id": id, "name": "read", "arguments": { "path": id } }
        ]));
        message["stopReason"] = json!("toolUse");
        let mut thought = assistant_component(message, &theme);
        let text = lines(&mut thought).join("\n");
        assert!(text.contains(&format!("Check {id}")), "{text}");
        rendered.push(text);
    }
    let mut answer = assistant_component(
        assistant_message(json!([{ "type": "text", "text": "Final answer." }])),
        &theme,
    );
    rendered.push(lines(&mut answer).join("\n"));
    let text = rendered.join("\n");
    assert!(text.contains("Final answer."), "{text}");
    assert!(!text.contains("Thought:"), "{text}");
    assert!(!text.contains("Thinking..."), "{text}");
}

#[test]
fn a_short_interruption_leaves_a_single_markdown_answer() {
    let theme = theme();
    let content = json!([
        { "type": "text", "text": "**Final " },
        { "type": "thinking", "thinking": "Check", "startedAt": 1, "endedAt": 1 },
        { "type": "text", "text": "an" },
        { "type": "thinking", "thinking": "Confirm", "startedAt": 2, "endedAt": 1001 },
        { "type": "text", "text": "swer.**" }
    ]);
    let original = content.clone();
    let mut component = assistant_component(assistant_message(content.clone()), &theme);
    assert_eq!(lines(&mut component), ["Check", "Confirm", "Final answer."]);
    component.set_hide_thinking_block(true);
    let hidden = lines(&mut component);
    assert_eq!(hidden.last().map(String::as_str), Some("Final answer."));
    let joined = hidden.join(" ");
    assert!(!joined.contains("Check"), "{joined}");
    assert!(!joined.contains("Confirm"), "{joined}");
    assert_eq!(content, original);
}

#[test]
fn adjacent_blocks_spanning_exactly_one_second_keep_one_heading_and_position() {
    let theme = theme();
    let mut component = assistant_component(
        assistant_message(json!([
            { "type": "text", "text": "Before" },
            { "type": "thinking", "thinking": "Part A", "startedAt": 0, "endedAt": 500 },
            { "type": "thinking", "thinking": "Part B", "startedAt": 500, "endedAt": 1000 },
            { "type": "text", "text": "After" }
        ])),
        &theme,
    );
    assert_eq!(
        lines(&mut component),
        ["Before", "Thought: 1.0s", "Part A", "Part B", "After"]
    );
}
