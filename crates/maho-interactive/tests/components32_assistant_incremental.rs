//! Port of senpi `test/assistant-message-incremental-render.test.ts`.

use std::rc::Rc;

use maho_interactive::components::assistant_message::AssistantMessageComponent;
use maho_interactive::components::markdown_transform::{MarkdownTransformer, get_markdown_theme};
use maho_interactive::theme::{ColorMode, Theme};
use maho_tui::tui::Component;
use serde_json::{Value, json};

fn theme() -> Theme {
    Theme::builtin("dark", ColorMode::Color256).expect("builtin theme")
}

fn component(message: Value, hide_thinking: bool, theme: &Theme) -> AssistantMessageComponent {
    AssistantMessageComponent::new(
        Some(message),
        hide_thinking,
        get_markdown_theme(theme),
        "Thinking...",
        1,
        Vec::new(),
        theme.clone(),
    )
}

#[test]
fn repeated_render_inputs_with_new_usage_reuse_the_rendered_children() {
    let theme = theme();
    let message = json!({
        "content": [{"type": "text", "text": "partial"}],
        "stopReason": "pending",
        "usage": {"output": 0, "totalTokens": 0}
    });
    let mut component = component(message.clone(), false, &theme);
    let before = component.render(80);
    let children = component
        .as_container()
        .expect("container")
        .children
        .clone();
    let mut repeated = message;
    repeated["usage"]["output"] = json!(12);
    repeated["usage"]["totalTokens"] = json!(12);

    component.update_content(&repeated, None);

    let current = &component.as_container().expect("container").children;
    assert_eq!(children.len(), current.len());
    assert!(children.iter().zip(current).all(|(a, b)| Rc::ptr_eq(a, b)));
    assert_eq!(component.render(80), before);
}

#[test]
fn the_drawn_message_edited_and_updated_again_rebuilds_to_the_fresh_render() {
    type Edit = (&'static str, Value, fn(&mut Value));
    let cases: Vec<Edit> = vec![
        (
            "its text grown",
            json!({"content": [{"type": "text", "text": "partial 한글"}], "stopReason": "pending"}),
            |message| {
                message["content"][0]["text"] = json!("partial 한글 \u{1F44D}\u{1F3FD} answer")
            },
        ),
        (
            "a block pushed",
            json!({"content": [{"type": "text", "text": "partial"}], "stopReason": "pending"}),
            |message| {
                if let Some(content) = message["content"].as_array_mut() {
                    content.push(json!({"type": "thinking", "thinking": "漢字 plan"}));
                }
            },
        ),
        (
            "an error stop",
            json!({"content": [{"type": "text", "text": "partial"}], "stopReason": "pending"}),
            |message| {
                message["stopReason"] = json!("error");
                message["errorMessage"] = json!("network disconnected");
            },
        ),
        (
            "its text grown beside a tool call",
            json!({"content": [
                {"type": "text", "text": "reading"},
                {"type": "toolCall", "id": "call-1", "name": "read", "arguments": {"path": "a.ts"}}
            ], "stopReason": "pending"}),
            |message| message["content"][0]["text"] = json!("reading the file"),
        ),
    ];
    let theme = theme();
    for (name, mut message, edit) in cases {
        let mut incremental = component(message.clone(), false, &theme);
        let before = incremental.render(80);

        edit(&mut message);
        incremental.update_content(&message, None);
        let after = incremental.render(80);

        assert_ne!(after, before, "{name}");
        assert_eq!(
            after,
            component(message, false, &theme).render(80),
            "{name}"
        );
    }
}

#[test]
fn a_message_edited_only_where_nothing_renders_keeps_the_built_render() {
    let cases = [
        (
            "a text-only message",
            json!([{"type": "text", "text": "partial"}]),
        ),
        (
            "a message with a tool call",
            json!([
                {"type": "text", "text": "partial"},
                {"type": "toolCall", "id": "call-1", "name": "read", "arguments": {"path": "a.ts"}}
            ]),
        ),
    ];
    let theme = theme();
    for (name, content) in cases {
        let mut message = json!({
            "content": content,
            "stopReason": "pending",
            "timestamp": 0,
            "usage": {"output": 0, "totalTokens": 0}
        });
        let mut component = component(message.clone(), false, &theme);
        let before = component.render(80);
        let children = component
            .as_container()
            .expect("container")
            .children
            .clone();

        message["timestamp"] = json!(42);
        message["responseId"] = json!("resp-2");
        message["usage"] = json!({"output": 7, "totalTokens": 7});
        component.update_content(&message, None);

        let current = &component.as_container().expect("container").children;
        assert_eq!(children.len(), current.len(), "{name}");
        assert!(
            children.iter().zip(current).all(|(a, b)| Rc::ptr_eq(a, b)),
            "{name}"
        );
        assert_eq!(component.render(80), before, "{name}");
    }
}

#[test]
fn a_drawn_message_drawn_again_at_the_same_width_returns_its_lines_marked_once() {
    let theme = theme();
    let mut component = component(
        json!({"content": [{"type": "text", "text": "answer"}], "stopReason": "stop"}),
        false,
        &theme,
    );

    let first = component.render(80);
    let second = component.render(80);

    assert_eq!(second, first);
    assert_eq!(
        second
            .first()
            .expect("a drawn line")
            .split("\x1b]133;A\x07")
            .count(),
        2
    );
}

#[test]
fn changed_deltas_match_a_fresh_component() {
    type Delta = (&'static str, Value, bool, fn(&mut Value));
    let cases: Vec<Delta> = vec![
        (
            "longer text slice",
            json!({"content": [{"type": "text", "text": "partial"}], "stopReason": "pending"}),
            false,
            |message| message["content"][0]["text"] = json!("partial answer"),
        ),
        (
            "hidden thinking finished in place",
            json!({"content": [{"type": "thinking", "thinking": "plan", "startedAt": 1000}], "stopReason": "pending"}),
            true,
            |message| message["content"][0]["endedAt"] = json!(4000),
        ),
        (
            "output token limit",
            json!({"content": [{"type": "text", "text": "partial"}], "stopReason": "pending"}),
            false,
            |message| message["stopReason"] = json!("length"),
        ),
        (
            "changed error",
            json!({"content": [{"type": "text", "text": "partial"}], "stopReason": "error", "errorMessage": "custom failure alpha"}),
            false,
            |message| message["errorMessage"] = json!("custom failure beta"),
        ),
        (
            "abort handed to compaction",
            json!({"content": [{"type": "text", "text": "partial"}], "stopReason": "aborted", "errorMessage": "Request was aborted"}),
            false,
            |message| message["abortSource"] = json!("compaction"),
        ),
        (
            "fallback diagnostics",
            json!({"content": [], "stopReason": "error", "errorMessage": "Server-side fallback (claude-fable-5 -> claude-opus-5) aborted by client policy"}),
            false,
            |message| {
                message["diagnostics"] =
                    json!([{"type": "server_fallback_aborted", "timestamp": 0}])
            },
        ),
        (
            "provider of a native block",
            json!({"content": [{"type": "providerNative", "subtype": "detail", "raw": {"data": 1}}], "provider": "first", "stopReason": "stop"}),
            false,
            |message| message["provider"] = json!("second"),
        ),
    ];
    let theme = theme();
    for (name, mut message, hide_thinking, change) in cases {
        let mut incremental = component(message.clone(), hide_thinking, &theme);
        let before = incremental.render(80);

        change(&mut message);
        incremental.update_content(&message, None);
        let after = incremental.render(80);
        let fresh = component(message, hide_thinking, &theme).render(80);

        assert_ne!(after, before, "{name}");
        assert_eq!(after, fresh, "{name}");
    }
}

#[test]
fn an_unsampled_text_change_is_not_hidden_by_the_bounded_signature() {
    let theme = theme();
    let mut text = "a".repeat(1024);
    let mut message =
        json!({"content": [{"type": "text", "text": text.clone()}], "stopReason": "pending"});
    let mut incremental = component(message.clone(), false, &theme);
    let before = incremental.render(80);

    text.replace_range(120..121, "b");
    message["content"][0]["text"] = json!(text);
    incremental.update_content(&message, None);
    let after = incremental.render(80);

    assert_ne!(after, before);
    assert_eq!(after, component(message, false, &theme).render(80));
}

#[test]
fn component_state_changes_still_refresh_after_a_repeated_delta() {
    let theme = theme();
    let message = json!({
        "content": [{"type": "thinking", "thinking": "plan", "startedAt": 1000}],
        "stopReason": "pending",
        "usage": {"output": 0}
    });
    let mut incremental = component(message.clone(), true, &theme);
    let before = incremental.render(80);
    let mut repeated = message;
    repeated["usage"]["output"] = json!(1);
    incremental.update_content(&repeated, None);

    incremental.set_hidden_thinking_label("Waiting...");
    let after = incremental.render(80);
    let mut fresh = component(repeated, true, &theme);
    fresh.set_hidden_thinking_label("Waiting...");

    assert_ne!(after, before);
    assert_eq!(after, fresh.render(80));
}

#[test]
fn changing_streaming_state_rebuilds_the_markdown_transform() {
    let theme = theme();
    let message =
        json!({"content": [{"type": "text", "text": "partial"}], "stopReason": "pending"});
    let transformer: MarkdownTransformer = Rc::new(|text, context| {
        let state = if context.is_streaming {
            "streaming"
        } else {
            "settled"
        };
        Ok(Some(format!("{text} {state}")))
    });
    let mut component = AssistantMessageComponent::new(
        Some(message.clone()),
        false,
        get_markdown_theme(&theme),
        "Thinking...",
        1,
        vec![transformer],
        theme,
    );
    let before = component.render(80).join("\n");

    component.update_content(&message, Some(true));
    let after = component.render(80).join("\n");

    assert!(before.contains("settled"));
    assert!(after.contains("streaming"));
}
