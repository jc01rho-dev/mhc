//! Port of senpi `test/suite/tool-card-streaming.test.ts` for the apply_patch card: after every delta,
//! resize, toggle or restart of the stream it must render what a card built fresh in that state renders.
use std::{cell::RefCell, rc::Rc, sync::Arc};

use maho_interactive::{
    components::tool_execution::{
        ToolExecutionComponent, ToolExecutionOptions, ToolExecutionPresentation,
    },
    theme::{ColorMode, Theme},
    tools::renderers::native::NativeToolRenderers,
};
use maho_tui::tui::Component;
use serde_json::{Value, json};

fn new_card(input: &str) -> ToolExecutionComponent {
    let renderers =
        NativeToolRenderers::new(Arc::new(maho_ext_gpt_apply_patch::render::renderers()))
            .without_spinner_frame();
    ToolExecutionComponent::new(
        "apply_patch",
        "call",
        args(input),
        ToolExecutionOptions::default(),
        Some(Rc::new(RefCell::new(renderers))),
        "/tmp/project",
        ToolExecutionPresentation::Classic,
        None,
        Theme::builtin("dark", ColorMode::Color256).expect("builtin theme"),
    )
}

fn args(input: &str) -> Value {
    json!({ "input": input })
}

fn added(path: &str, count: usize, line: impl Fn(usize) -> String) -> String {
    let body = (0..count)
        .map(|index| format!("+{}\n", line(index)))
        .collect::<String>();
    format!("*** Add File: {path}\n{body}")
}

fn patch(hunks: &[&str]) -> String {
    format!("*** Begin Patch\n{}*** End Patch\n", hunks.concat())
}

fn multi_file() -> String {
    patch(&[
        &added("src/added.ts", 20, |index| {
            format!("export const added{index} = {index};")
        }),
        "*** Update File: src/updated.ts\n@@ export function update()\n const kept = 1;\n-const before = 2;\n+const after = 2;\n@@\n",
        &(0..16)
            .map(|index| format!("+\tconst inserted{index} = {index};\n"))
            .collect::<String>(),
        "*** Delete File: src/deleted.ts\n*** Update File: src/moved.ts\n*** Move to: src/renamed.ts\n@@\n-old\n+new\n",
        &added("docs/notes.txt", 15, |index| {
            format!("note {index} {}", "long words wrap ".repeat(9))
        }),
    ])
}

fn deltas(text: &str) -> Vec<&str> {
    (37..text.len())
        .step_by(37)
        .chain([text.len()])
        .map(|end| &text[..end])
        .collect()
}

#[test]
fn a_streaming_apply_patch_card_renders_like_a_fresh_card_after_every_delta() {
    let several = multi_file();
    let restarted = patch(&[&added("b.ts", 25, |index| {
        format!("const b{index} = {index};")
    })]);
    let first = deltas(&several);
    let head = &first[..first.len() / 2];
    for (name, inputs) in [
        ("several files", first.clone()),
        ("a restarted patch", [head, &deltas(&restarted)].concat()),
    ] {
        let mut card = new_card(inputs[0]);
        for (index, input) in inputs.iter().enumerate() {
            card.update_args(args(input));
            let share = index * 10 / inputs.len();
            let expanded = (2..8).contains(&share);
            if card.is_expanded() != expanded {
                card.set_expanded(expanded);
            } else if share == 5 {
                card.invalidate();
            }
            let width = match share {
                0..=2 => 80,
                3..=5 => 40,
                _ => 120,
            };
            let mut fresh = new_card(input);
            fresh.set_expanded(expanded);
            assert_eq!(
                card.render(width),
                fresh.render(width),
                "{name}: delta {index} at width {width}"
            );
        }
    }
}

#[test]
fn a_spinner_step_leaves_a_streaming_apply_patch_card_untouched() {
    let input = multi_file();
    let mut card = new_card(&input[..input.len() / 2]);
    let before = card.render(80);
    assert!(!card.is_animating());
    for step in 0..10 {
        assert!(!card.tick(step * 80));
    }
    assert_eq!(card.render(80), before);
}
