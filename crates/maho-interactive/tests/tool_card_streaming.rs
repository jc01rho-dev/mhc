//! Port of senpi `test/suite/tool-card-streaming.test.ts` and `test/suite/tool-card-diff-render.test.ts`
//! for the write and edit cards; the apply_patch cases run in `maho-ext-gpt-apply-patch`.
//!
//! Tool cards keep what a delta or a rebuild leaves unchanged; after every step a card must render
//! what a card built fresh in that state renders. The theme events are not ported here: a card keeps
//! the theme it was built with, so the renderer unit tests cover another theme.
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use maho_interactive::components::tool_execution::{
    ToolExecutionComponent, ToolExecutionOptions, ToolExecutionPresentation,
};
use maho_interactive::components::tool_execution_types::ToolExecutionResult;
use maho_interactive::theme::{ColorMode, Theme};
use maho_interactive::tools::renderers::{
    RenderedComponent, ToolRenderContext, ToolRenderResultOptions, ToolRenderers,
    create_tool_renderer,
};
use maho_tools::definition::{RenderShell, ToolContent, ToolResult};
use maho_tui::tui::Component;
use serde_json::{Value, json};

const WORDS: [&str; 8] = [
    "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel",
];

fn long_line(index: usize) -> String {
    let length = 150 + (index * 37) % 101;
    let mut line = format!("export const line{index} = \"");
    let mut word = index;
    while line.len() < length - 2 {
        line.push_str(WORDS[word % WORDS.len()]);
        line.push(' ');
        word += 3;
    }
    line.truncate(length - 2);
    line.push_str("\";");
    line
}

fn lines(count: usize, separator: &str, line: impl Fn(usize) -> String) -> String {
    (0..count).map(line).collect::<Vec<_>>().join(separator)
}

fn new_card(
    tool: &str,
    args: &Value,
    renderers: Option<Rc<RefCell<dyn ToolRenderers>>>,
    theme: &Theme,
) -> ToolExecutionComponent {
    ToolExecutionComponent::new(
        tool,
        "call",
        args.clone(),
        ToolExecutionOptions::default(),
        renderers,
        "/tmp/project",
        ToolExecutionPresentation::Classic,
        None,
        theme.clone(),
    )
}

fn theme() -> Theme {
    Theme::builtin("dark", ColorMode::Color256).expect("builtin theme")
}

fn deltas(text: &str) -> Vec<&str> {
    (37..text.len())
        .step_by(97)
        .chain([text.len()])
        .map(|end| &text[..end])
        .collect()
}

#[test]
fn a_streaming_write_card_renders_like_a_fresh_card_after_every_delta() {
    let theme = theme();
    let long = lines(60, "\n", long_line);
    let plain = lines(30, "\n", long_line);
    let crlf = format!(
        "{}\r\n\r\n\n\n",
        lines(55, "\r\n", |index| format!(
            "\tconst value{index} = \"{}\";",
            WORDS[index % WORDS.len()]
        ))
    );
    let restarted = lines(40, "\n", |index| {
        format!("const restarted{index} = {index};")
    });
    let restart_head = deltas(&plain);
    let restart_head = &restart_head[..restart_head.len() / 2];
    for (name, path, contents) in [
        ("long lines", "src/long.ts", deltas(&long)),
        ("plain text", "notes.txt", deltas(&plain)),
        ("CRLF and tabs", "src/crlf.ts", deltas(&crlf)),
        (
            "a restarted file",
            "src/restart.ts",
            [restart_head, &deltas(&restarted)].concat(),
        ),
    ] {
        let args = |content: &str| json!({ "path": path, "content": content });
        let mut card = new_card("write", &args(contents[0]), None, &theme);
        let (mut expanded, mut width) = (false, 80);
        for (index, content) in contents.iter().enumerate() {
            card.update_args(args(content));
            match index * 10 / contents.len() {
                2..=7 if !expanded => {
                    expanded = true;
                    card.set_expanded(true);
                }
                8.. if expanded => {
                    expanded = false;
                    card.set_expanded(false);
                }
                5 => card.invalidate(),
                _ => {}
            }
            width = match index * 10 / contents.len() {
                3..=5 => 40,
                6.. => 120,
                _ => width,
            };
            let mut fresh = new_card("write", &args(content), None, &theme);
            fresh.set_expanded(expanded);
            assert_eq!(
                card.render(width),
                fresh.render(width),
                "{name}: delta {index} at width {width}"
            );
        }
    }
}

#[derive(Clone)]
struct CardState {
    args: Value,
    args_complete: bool,
    execution_started: bool,
    result: Option<ToolExecutionResult>,
    expanded: bool,
}

fn build_card(tool: &str, state: &CardState, theme: &Theme) -> ToolExecutionComponent {
    let mut card = new_card(tool, &state.args, None, theme);
    card.set_expanded(state.expanded);
    if state.args_complete {
        card.set_args_complete();
    }
    if state.execution_started {
        card.mark_execution_started();
    }
    if let Some(result) = &state.result {
        card.update_result(result.clone(), false);
    }
    card
}

#[test]
fn a_rebuilt_edit_or_write_card_renders_like_a_fresh_card() {
    let theme = theme();
    let content = lines(20, "\n", long_line);
    let diff = lines(20, "\n", |index| {
        format!("+{:>2} {}", index + 1, long_line(index))
    });
    for (tool, args, details) in [
        (
            "edit",
            json!({ "path": "file.ts" }),
            json!({ "diff": diff }),
        ),
        (
            "write",
            json!({ "path": "file.ts", "content": content }),
            Value::Null,
        ),
    ] {
        let result = |is_error: bool| ToolExecutionResult {
            content: vec![ToolContent::text(if is_error { "failed" } else { "ok" })],
            details: Some(details.clone()),
            is_error,
        };
        let mut state = CardState {
            args,
            args_complete: false,
            execution_started: false,
            result: None,
            expanded: false,
        };
        let mut card = build_card(tool, &state, &theme);
        for step in [
            "redraw",
            "expand while streaming",
            "invalidate while streaming",
            "args complete",
            "execution started",
            "result",
            "collapse",
            "invalidate",
            "expand",
            "error",
        ] {
            match step {
                "redraw" => card.update_args(state.args.clone()),
                "expand while streaming" | "expand" => {
                    state.expanded = true;
                    card.set_expanded(true);
                }
                "collapse" => {
                    state.expanded = false;
                    card.set_expanded(false);
                }
                "args complete" => {
                    state.args_complete = true;
                    card.set_args_complete();
                }
                "execution started" => {
                    state.execution_started = true;
                    card.mark_execution_started();
                }
                "result" | "error" if tool == "edit" && step == "error" => continue,
                "result" | "error" => {
                    let result = result(step == "error");
                    state.result = Some(result.clone());
                    card.update_result(result, false);
                }
                _ => card.invalidate(),
            }
            let mut fresh = build_card(tool, &state, &theme);
            for width in [80, 40, 120] {
                assert_eq!(
                    card.render(width),
                    fresh.render(width),
                    "{tool}: {step} at width {width}"
                );
            }
        }
    }
}

struct CountedRenderers {
    inner: Rc<RefCell<dyn ToolRenderers>>,
    calls: Rc<Cell<usize>>,
    draws_spinner_frame: bool,
}

impl ToolRenderers for CountedRenderers {
    fn render_shell(&self) -> RenderShell {
        self.inner.borrow().render_shell()
    }
    fn draws_spinner_frame(&self) -> bool {
        self.draws_spinner_frame || self.inner.borrow().draws_spinner_frame()
    }
    fn render_call(
        &mut self,
        theme: &Theme,
        context: &ToolRenderContext<'_>,
    ) -> Option<RenderedComponent> {
        self.calls.set(self.calls.get() + 1);
        self.inner.borrow_mut().render_call(theme, context)
    }
    fn render_result(
        &mut self,
        result: &ToolResult,
        options: ToolRenderResultOptions,
        theme: &Theme,
        context: &ToolRenderContext<'_>,
    ) -> Option<RenderedComponent> {
        self.inner
            .borrow_mut()
            .render_result(result, options, theme, context)
    }
}

#[test]
fn spinner_steps_rebuild_a_streaming_card_only_when_its_renderer_draws_the_frame() {
    let theme = theme();
    for (tool, args) in [
        ("edit", json!({ "path": "file.ts" })),
        (
            "write",
            json!({ "path": "file.ts", "content": lines(12, "\n", long_line) }),
        ),
    ] {
        for draws_spinner_frame in [false, true] {
            let calls = Rc::new(Cell::new(0));
            let renderers = CountedRenderers {
                inner: create_tool_renderer(tool).expect("built-in renderer"),
                calls: Rc::clone(&calls),
                draws_spinner_frame,
            };
            let mut card = new_card(tool, &args, Some(Rc::new(RefCell::new(renderers))), &theme);
            let before = card.render(80);
            let calls_before = calls.get();
            assert_eq!(card.is_animating(), draws_spinner_frame, "{tool}");
            for step in 0..10 {
                assert_eq!(card.tick(step * 80), draws_spinner_frame, "{tool}");
            }
            let steps = if draws_spinner_frame { 10 } else { 0 };
            assert_eq!(calls.get() - calls_before, steps, "{tool}");
            assert_eq!(card.render(80), before, "{tool}");
        }
    }
}
