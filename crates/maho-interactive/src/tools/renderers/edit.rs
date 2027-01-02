//! Port of `core/tools/renderers/edit.ts`.
use std::cell::RefCell;
use std::rc::Rc;

use maho_tools::definition::ToolResult;
use maho_tools::edit_diff::{Edit, preview_edits};
use maho_tools::path_utils::resolve_to_cwd;
use maho_tui::components::box_::Box as TuiBox;
use maho_tui::components::spacer::Spacer;
use maho_tui::components::text::Text;
use maho_tui::tui::{Component, Container};
use serde_json::Value;

use super::{
    RenderedComponent, ToolRenderContext, ToolRenderResultOptions, ToolRenderers, same_children,
    update_or_create,
};
use crate::theme::{Theme, ThemeBg, ThemeColor};
use crate::tools::diff_render::{count_diff_changes, render_tool_diff};
use crate::tools::render_utils::{render_tool_path, str_value};

#[derive(Clone, Debug)]
pub enum EditPreview {
    Diff {
        diff: String,
        first_changed_line: Option<usize>,
    },
    Error {
        error: String,
    },
}

struct RenderablePreviewInput {
    path: String,
    edits: Vec<Edit>,
}

fn get_renderable_preview_input(args: Option<&Value>) -> Option<RenderablePreviewInput> {
    let args = args?;
    let path = match args.get("path") {
        Some(Value::String(path)) => path.clone(),
        _ => match args.get("file_path") {
            Some(Value::String(path)) => path.clone(),
            _ => return None,
        },
    };
    if path.is_empty() {
        return None;
    }
    if let Some(edits) = args.get("edits").and_then(Value::as_array)
        && !edits.is_empty()
        && edits.iter().all(|edit| {
            edit.get("oldText").is_some_and(Value::is_string)
                && edit.get("newText").is_some_and(Value::is_string)
        })
    {
        return Some(RenderablePreviewInput {
            path,
            edits: edits
                .iter()
                .map(|edit| Edit {
                    old_text: edit
                        .get("oldText")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    new_text: edit
                        .get("newText")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                })
                .collect(),
        });
    }
    if args.get("oldText").is_some_and(Value::is_string)
        && args.get("newText").is_some_and(Value::is_string)
    {
        return Some(RenderablePreviewInput {
            path,
            edits: vec![Edit {
                old_text: args
                    .get("oldText")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                new_text: args
                    .get("newText")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            }],
        });
    }
    None
}

fn compute_preview(input: &RenderablePreviewInput, cwd: &str) -> EditPreview {
    let absolute_path = resolve_to_cwd(&input.path, std::path::Path::new(cwd));
    let Ok(bytes) = std::fs::read(&absolute_path) else {
        return EditPreview::Error {
            error: format!("Could not edit file: {}.", input.path),
        };
    };
    match preview_edits(&input.path, &bytes, &input.edits) {
        Ok(diff) => EditPreview::Diff {
            diff: diff.diff,
            first_changed_line: diff.first_changed_line,
        },
        Err(error) => EditPreview::Error {
            error: error.to_string(),
        },
    }
}

fn preview_args_key(input: Option<&RenderablePreviewInput>) -> Option<String> {
    let input = input?;
    let edits: Vec<Value> = input
        .edits
        .iter()
        .map(|edit| serde_json::json!({ "oldText": edit.old_text, "newText": edit.new_text }))
        .collect();
    Some(serde_json::json!({ "path": input.path, "edits": edits }).to_string())
}

fn format_edit_call(args: Option<&Value>, theme: &Theme, cwd: &str) -> String {
    let raw_path = args
        .and_then(|args| str_value(args.get("file_path").or_else(|| args.get("path"))))
        .flatten();
    format!(
        "{} {}",
        theme.fg(ThemeColor::ToolTitle, &theme.bold("edit")),
        render_tool_path(raw_path, theme, cwd, None)
    )
}

fn get_edit_header_bg(
    preview: Option<&EditPreview>,
    settled_error: bool,
    theme: &Theme,
) -> Rc<dyn Fn(&str) -> String> {
    match preview {
        Some(EditPreview::Error { .. }) => {
            let theme = theme.clone();
            Rc::new(move |text| theme.bg(ThemeBg::ToolErrorBg, text))
        }
        Some(EditPreview::Diff { .. }) => {
            let theme = theme.clone();
            Rc::new(move |text| theme.bg(ThemeBg::ToolSuccessBg, text))
        }
        None if settled_error => {
            let theme = theme.clone();
            Rc::new(move |text| theme.bg(ThemeBg::ToolErrorBg, text))
        }
        None => {
            let theme = theme.clone();
            Rc::new(move |text| theme.bg(ThemeBg::ToolPendingBg, text))
        }
    }
}

/// What a diff body rendered from: the same diff, path and theme render to the same text.
struct EditBodyInputs {
    diff: String,
    file_path: Option<String>,
    theme: Theme,
}

/// The edit call card. Its diff body keeps its text and wrapped lines across a rebuild that leaves
/// the text unchanged.
struct EditCallComponent {
    container: TuiBox,
    header: Rc<RefCell<Text>>,
    body_spacer: Rc<RefCell<Spacer>>,
    body: Rc<RefCell<Text>>,
    /// Set while `body` holds a rendered diff.
    body_inputs: Option<EditBodyInputs>,
}

impl EditCallComponent {
    fn new() -> Self {
        Self {
            container: TuiBox::with_padding(1, 1),
            header: Rc::new(RefCell::new(Text::with_padding("", 0, 0))),
            body_spacer: Rc::new(RefCell::new(Spacer::new(1))),
            body: Rc::new(RefCell::new(Text::with_padding("", 0, 0))),
            body_inputs: None,
        }
    }

    fn show_children(&mut self, children: Vec<RenderedComponent>) {
        if same_children(&self.container.children, &children) {
            return;
        }
        self.container.detach_all();
        for child in children {
            self.container.add_child(child);
        }
    }

    fn show_diff(&mut self, diff: &str, file_path: Option<String>, theme: &Theme) {
        if self.body_inputs.as_ref().is_some_and(|inputs| {
            inputs.diff == diff
                && inputs.file_path == file_path
                && inputs.theme.identity() == theme.identity()
        }) {
            return;
        }
        note_diff_body_render();
        self.body
            .borrow_mut()
            .set_text(render_tool_diff(diff, file_path.as_deref(), theme));
        self.body_inputs = Some(EditBodyInputs {
            diff: diff.to_owned(),
            file_path,
            theme: theme.clone(),
        });
    }

    fn update(
        &mut self,
        args: Option<&Value>,
        preview: Option<&EditPreview>,
        settled_error: bool,
        theme: &Theme,
        cwd: &str,
    ) {
        self.container
            .set_bg_fn(Some(get_edit_header_bg(preview, settled_error, theme)));
        let mut title = format_edit_call(args, theme, cwd);
        if let Some(EditPreview::Diff { diff, .. }) = preview {
            let (added, removed) = count_diff_changes(diff);
            title.push_str(&theme.fg(ThemeColor::Muted, &format!(" (+{added}/-{removed})")));
        }
        self.header.borrow_mut().set_text(title);
        let header: RenderedComponent = self.header.clone();
        match preview {
            None => {
                self.show_children(vec![header]);
                return;
            }
            Some(EditPreview::Error { error }) => {
                self.body_inputs = None;
                self.body
                    .borrow_mut()
                    .set_text(theme.fg(ThemeColor::Error, error));
            }
            Some(EditPreview::Diff { diff, .. }) => {
                let file_path = args
                    .and_then(|args| str_value(args.get("file_path").or_else(|| args.get("path"))))
                    .flatten();
                self.show_diff(diff, file_path, theme);
            }
        }
        let body_spacer: RenderedComponent = self.body_spacer.clone();
        let body: RenderedComponent = self.body.clone();
        self.show_children(vec![header, body_spacer, body]);
    }
}

impl Component for EditCallComponent {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn invalidate(&mut self) {
        self.container.invalidate();
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

fn format_edit_result(
    args: Option<&Value>,
    preview: Option<&EditPreview>,
    result: &ToolResult,
    theme: &Theme,
    is_error: bool,
) -> Option<String> {
    let raw_path = args
        .and_then(|args| str_value(args.get("file_path").or_else(|| args.get("path"))))
        .flatten();
    let preview_diff = match preview {
        Some(EditPreview::Diff { diff, .. }) => Some(diff.clone()),
        _ => None,
    };
    let preview_error = match preview {
        Some(EditPreview::Error { error }) => Some(error.clone()),
        _ => None,
    };
    if is_error {
        let error_text = result
            .content
            .iter()
            .filter_map(|content| match content {
                maho_tools::definition::ToolContent::Text { text, .. } => Some(text.clone()),
                maho_tools::definition::ToolContent::Image { .. }
                | maho_tools::definition::ToolContent::Audio { .. }
                | maho_tools::definition::ToolContent::Video { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if error_text.is_empty() || Some(error_text.clone()) == preview_error {
            return None;
        }
        return Some(theme.fg(ThemeColor::Error, &error_text));
    }
    let result_diff = result
        .details
        .as_ref()
        .and_then(|details| details.get("diff"))
        .and_then(Value::as_str);
    if let Some(result_diff) = result_diff
        && Some(result_diff.to_owned()) != preview_diff
    {
        return Some(render_tool_diff(result_diff, raw_path.as_deref(), theme));
    }
    None
}

#[derive(Default)]
pub struct EditRenderers {
    preview: Option<EditPreview>,
    preview_args_key: Option<String>,
    settled_error: bool,
}

impl ToolRenderers for EditRenderers {
    fn is_built_in(&self) -> bool {
        true
    }
    fn rebuild_call_after_result(&self) -> bool {
        true
    }
    fn draws_spinner_frame(&self) -> bool {
        false
    }
    fn render_call(
        &mut self,
        theme: &Theme,
        context: &ToolRenderContext<'_>,
    ) -> Option<RenderedComponent> {
        let preview_input = get_renderable_preview_input(Some(context.args));
        let args_key = preview_args_key(preview_input.as_ref());
        if self.preview_args_key != args_key {
            self.preview = None;
            self.preview_args_key = args_key;
            self.settled_error = false;
        }
        if context.args_complete && preview_input.is_some() && self.preview.is_none() {
            self.preview = preview_input
                .as_ref()
                .map(|input| compute_preview(input, context.cwd));
        }
        Some(update_or_create(
            context.last_component,
            EditCallComponent::new,
            |component: &mut EditCallComponent| {
                component.update(
                    Some(context.args),
                    self.preview.as_ref(),
                    self.settled_error,
                    theme,
                    context.cwd,
                );
            },
        ))
    }

    fn render_result(
        &mut self,
        result: &ToolResult,
        _options: ToolRenderResultOptions,
        theme: &Theme,
        context: &ToolRenderContext<'_>,
    ) -> Option<RenderedComponent> {
        let result_diff = if !context.is_error {
            result
                .details
                .as_ref()
                .and_then(|details| details.get("diff"))
                .and_then(Value::as_str)
        } else {
            None
        };
        if let Some(result_diff) = result_diff {
            self.preview = Some(EditPreview::Diff {
                diff: result_diff.to_owned(),
                first_changed_line: result
                    .details
                    .as_ref()
                    .and_then(|details| details.get("firstChangedLine"))
                    .and_then(Value::as_u64)
                    .map(|value| value as usize),
            });
        }
        self.settled_error = context.is_error;

        let mut component = Container::new();
        if let Some(output) = format_edit_result(
            Some(context.args),
            self.preview.as_ref(),
            result,
            theme,
            context.is_error,
        ) {
            component.add_child(Rc::new(RefCell::new(Spacer::new(1))));
            component.add_child(Rc::new(RefCell::new(Text::with_padding(output, 1, 0))));
        }
        Some(Rc::new(RefCell::new(component)))
    }
}

#[cfg(test)]
fn note_diff_body_render() {
    body_meter::record();
}

#[cfg(not(test))]
fn note_diff_body_render() {}

#[cfg(test)]
mod body_meter {
    use std::cell::Cell;

    thread_local! {
        static DIFF_BODIES: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn record() {
        DIFF_BODIES.with(|cell| cell.set(cell.get() + 1));
    }

    pub(super) fn take() -> usize {
        DIFF_BODIES.with(|cell| cell.take())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ColorMode;

    #[test]
    fn a_rebuild_renders_the_diff_body_again_only_when_its_inputs_change() {
        let dark = Theme::builtin("dark", ColorMode::Color256).expect("dark theme");
        let light = Theme::builtin("light", ColorMode::Color256).expect("light theme");
        let args = serde_json::json!({ "path": "src/a.rs" });
        let diff = |text: &str| EditPreview::Diff {
            diff: text.to_owned(),
            first_changed_line: None,
        };
        let first = diff("-1 let a = 1;\n+1 let a = 2;");
        let second = diff("+1 let b = 1;");
        let error = EditPreview::Error {
            error: "no match".to_owned(),
        };
        let mut kept = EditCallComponent::new();
        let _ = body_meter::take();
        for (label, preview, settled_error, theme, renders) in [
            ("no preview", None, false, &dark, 0),
            ("diff", Some(&first), false, &dark, 1),
            ("same diff", Some(&first), false, &dark, 0),
            ("another diff", Some(&second), false, &dark, 1),
            ("another theme", Some(&second), false, &light, 1),
            ("error", Some(&error), true, &light, 0),
            ("diff after an error", Some(&second), false, &light, 1),
            ("preview gone", None, true, &light, 0),
        ] {
            kept.update(Some(&args), preview, settled_error, theme, "/tmp");
            assert_eq!(body_meter::take(), renders, "{label}");
            let mut fresh = EditCallComponent::new();
            fresh.update(Some(&args), preview, settled_error, theme, "/tmp");
            let _ = body_meter::take();
            for width in [40, 80] {
                assert_eq!(
                    kept.render(width),
                    fresh.render(width),
                    "{label} at {width}"
                );
            }
        }
    }

    #[test]
    fn preview_of_a_cp949_file_shows_its_text() {
        let directory = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            directory.path().join("f.txt"),
            b"\xc7\xd1\xb1\xdb\r\nabc\r\n",
        )
        .expect("write");
        let input = RenderablePreviewInput {
            path: "f.txt".into(),
            edits: vec![Edit {
                old_text: "abc".into(),
                new_text: "가".into(),
            }],
        };
        let preview = compute_preview(&input, &directory.path().to_string_lossy());
        assert!(
            matches!(&preview, EditPreview::Diff { diff, .. } if diff == " 1 한글\n-2 abc\n+2 가"),
            "{preview:?}"
        );
    }
}
