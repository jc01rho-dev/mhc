//! Port of `components/tool-execution-renderer.ts`.
use std::cell::RefCell;
use std::rc::Rc;

use maho_tools::definition::{RenderShell, ToolResult};
use maho_tui::components::box_::Box as TuiBox;
use maho_tui::components::text::Text;
use maho_tui::tui::{Component, Container};
use serde_json::Value;

use super::tool_execution_fallback::{
    create_tool_call_fallback_with_args, create_tool_result_fallback,
    format_tool_execution_fallback,
};
use super::tool_execution_types::ToolExecutionRenderState;
use super::tool_renderer_boundary::{CreateFallback, ToolRendererBoundary};
use crate::theme::{Theme, ThemeBg, ThemeColor};
use crate::tool_progress::{format_tool_progress_line, read_tool_progress};
use crate::tools::renderers::{
    RenderedComponent, ToolRenderContext, ToolRenderers, create_tool_renderer, same_children,
};

pub struct ToolExecutionIdentity {
    pub tool_name: String,
    pub tool_call_id: String,
    pub cwd: String,
}

/// `renderShell` of each built-in tool definition, built once per cwd in a process-wide map
/// (unbounded, like senpi's per-cwd definition cache) instead of once per card.
fn built_in_render_shell(tool_name: &str, cwd: &str) -> RenderShell {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::{Arc, Mutex, OnceLock};
    type ShellsByCwd = HashMap<String, Arc<BTreeMap<String, RenderShell>>>;
    static SHELLS: OnceLock<Mutex<ShellsByCwd>> = OnceLock::new();
    let table = {
        let mut map = SHELLS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(map.entry(cwd.to_owned()).or_insert_with(|| {
            Arc::new(
                maho_tools::index::create_all_tool_definitions(
                    std::path::Path::new(cwd),
                    maho_tools::index::ToolsOptions::default(),
                )
                .into_iter()
                .filter_map(|(name, definition)| definition.render_shell.map(|shell| (name, shell)))
                .collect(),
            )
        }))
    };
    table
        .get(tool_name)
        .copied()
        .unwrap_or(RenderShell::Default)
}

/// The component a renderer returned for its call or result, with the boundary that shows it.
struct RenderedSlot {
    component: RenderedComponent,
    boundary: Rc<RefCell<ToolRendererBoundary>>,
}

/// The component to hand back to its renderer: one that failed is dropped, so the next rebuild
/// gets a new boundary.
fn last_component(slot: Option<&RenderedSlot>) -> Option<RenderedComponent> {
    slot.filter(|slot| !slot.boundary.borrow().has_failed())
        .map(|slot| Rc::clone(&slot.component))
}

/// A renderer that returns its last component keeps the boundary that shows it.
fn show_component(
    slot: &mut Option<RenderedSlot>,
    component: RenderedComponent,
    create_fallback: CreateFallback,
) -> RenderedComponent {
    if let Some(current) = slot.as_ref()
        && Rc::ptr_eq(&current.component, &component)
        && !current.boundary.borrow().has_failed()
    {
        current.boundary.borrow_mut().set_fallback(create_fallback);
        return current.boundary.clone();
    }
    let boundary = Rc::new(RefCell::new(ToolRendererBoundary::new(
        Rc::clone(&component),
        create_fallback,
        Box::new(|| {}),
    )));
    *slot = Some(RenderedSlot {
        component,
        boundary: boundary.clone(),
    });
    boundary
}

pub struct ToolExecutionRenderer {
    identity: ToolExecutionIdentity,
    built_in: Option<Rc<RefCell<dyn ToolRenderers>>>,
    custom: Option<Rc<RefCell<dyn ToolRenderers>>>,
    /// `renderShell` of the built-in tool definition found by name, which is where the shell
    /// actually lives: `maho_tools`'s `edit` definition declares `RenderShell::Own`. The renderer
    /// registry only supplies `renderCall`/`renderResult`, so the shell has to be read from the
    /// definition.
    built_in_shell: RenderShell,
    content_box: TuiBox,
    content_text: Text,
    self_render_container: Container,
    state: ToolExecutionRenderState,
    theme: Theme,
    on_invalidate: Rc<dyn Fn()>,
    /// Whether the last `update` drew a progress line, which shows the spinner frame.
    shows_progress: bool,
    call_slot: Option<RenderedSlot>,
    result_slot: Option<RenderedSlot>,
}

impl ToolExecutionRenderer {
    pub fn new(
        identity: ToolExecutionIdentity,
        state: ToolExecutionRenderState,
        custom: Option<Rc<RefCell<dyn ToolRenderers>>>,
        theme: Theme,
        on_invalidate: Rc<dyn Fn()>,
    ) -> Self {
        // PERF-DIVERGENCE(senpi core/tools/renderers/index.ts): upstream shares singleton renderers; this port builds only the card's own renderer instead of all 8 and discarding 7. Same type and default state.
        let built_in = create_tool_renderer(identity.tool_name.as_str());
        let built_in_shell = built_in_render_shell(&identity.tool_name, &identity.cwd);
        Self {
            identity,
            built_in,
            custom,
            built_in_shell,
            content_box: TuiBox::with_padding(1, 1),
            content_text: Text::with_padding(String::new(), 1, 1),
            self_render_container: Container::new(),
            state,
            theme,
            on_invalidate,
            shows_progress: false,
            call_slot: None,
            result_slot: None,
        }
    }

    /// senpi `releaseContent`: detach every built child and renderer component and reset the state,
    /// so a card scrolled above kept history holds no rendered tree until it is shown again.
    pub fn release_content(&mut self) {
        self.content_box.detach_all();
        self.self_render_container.clear();
        self.content_text.set_text(String::new());
        self.call_slot = None;
        self.result_slot = None;
        self.state = ToolExecutionRenderState {
            args: Value::Null,
            execution_started: false,
            args_complete: false,
            is_partial: false,
            expanded: false,
            show_images: false,
            spinner_frame: Some(0),
            result: None,
            is_error: false,
            now_ms: 0.0,
        };
    }

    pub fn has_renderer_definition(&self) -> bool {
        self.built_in.is_some() || self.custom.is_some()
    }

    pub fn has_result_renderer(&self) -> bool {
        // senpi's `hasResultRenderer` asks the renderer the card actually chose: the definition's
        // own, else the built-in's.
        match (&self.custom, &self.built_in) {
            (Some(custom), _) => custom.borrow().has_result_renderer(),
            (None, Some(built_in)) => built_in.borrow().has_result_renderer(),
            (None, None) => false,
        }
    }

    pub fn render_shell(&self) -> RenderShell {
        if let Some(custom) = &self.custom {
            let shell = custom.borrow().render_shell();
            if shell != RenderShell::Default {
                return shell;
            }
        }
        self.built_in_shell
    }

    fn get_call_renderer(&self) -> Option<Rc<RefCell<dyn ToolRenderers>>> {
        self.custom.clone().or_else(|| self.built_in.clone())
    }

    /// Whether the card shows the spinner frame: a progress line, or a renderer that draws it.
    pub fn draws_spinner_frame(&self) -> bool {
        self.shows_progress
            || self
                .get_call_renderer()
                .is_some_and(|renderer| renderer.borrow().draws_spinner_frame())
    }

    fn context<'a>(
        &'a self,
        last_component: Option<&'a RenderedComponent>,
    ) -> ToolRenderContext<'a> {
        ToolRenderContext {
            args: &self.state.args,
            tool_call_id: &self.identity.tool_call_id,
            cwd: &self.identity.cwd,
            execution_started: self.state.execution_started,
            args_complete: self.state.args_complete,
            is_partial: self.state.is_partial,
            expanded: self.state.expanded,
            show_images: self.state.show_images,
            is_error: self.state.is_error,
            has_result: self.state.result.is_some(),
            spinner_frame: self.state.spinner_frame,
            now_ms: self.state.now_ms,
            invalidate: Rc::clone(&self.on_invalidate),
            last_component,
        }
    }

    pub fn update(&mut self, state: ToolExecutionRenderState) {
        self.state = state;
        let background: Rc<dyn Fn(&str) -> String> = if self.state.is_partial {
            let theme = self.theme.clone();
            Rc::new(move |text: &str| theme.bg(ThemeBg::ToolPendingBg, text))
        } else if self.state.is_error {
            let theme = self.theme.clone();
            Rc::new(move |text: &str| theme.bg(ThemeBg::ToolErrorBg, text))
        } else {
            let theme = self.theme.clone();
            Rc::new(move |text: &str| theme.bg(ThemeBg::ToolSuccessBg, text))
        };

        let progress = if self.state.is_partial {
            self.state
                .result
                .as_ref()
                .and_then(|result| result.details.as_ref())
                .and_then(read_tool_progress)
        } else {
            None
        };
        self.shows_progress = progress.is_some();

        if !self.has_renderer_definition() {
            self.content_text.set_custom_bg_fn(Some(background));
            let result = self
                .state
                .result
                .as_ref()
                .map(|result| result.as_tool_result());
            let mut text = format_tool_execution_fallback(
                &self.identity.tool_name,
                &self.state.args,
                result.as_ref(),
                self.state.show_images,
                &self.theme,
            );
            if let Some(progress) = &progress {
                text += &format!(
                    "\n{}",
                    format_tool_progress_line(
                        progress,
                        self.state.now_ms,
                        self.state.spinner_frame
                    )
                );
            }
            self.content_text.set_text(text);
            return;
        }

        let use_self = self.render_shell() == RenderShell::Own;
        if !use_self {
            self.content_box.set_bg_fn(Some(background));
        }
        // senpi's edit renderer rebuilds its call component inside `renderResult`, because the call
        // body and its background show the preview the result settles. A renderer that asks for
        // this gets its call child built after the result has run, then committed first so the
        // child order still matches senpi's.
        let rebuild_call_after_result = self
            .get_call_renderer()
            .is_some_and(|renderer| renderer.borrow().rebuild_call_after_result());
        let mut call_child = if rebuild_call_after_result {
            None
        } else {
            self.render_call()
        };
        let result_child = if self.state.result.is_some() {
            self.render_result()
        } else {
            None
        };
        if rebuild_call_after_result {
            call_child = self.render_call();
        }
        let mut children: Vec<RenderedComponent> = Vec::new();
        children.extend(call_child);
        children.extend(result_child);
        if let Some(progress) = &progress {
            let line =
                format_tool_progress_line(progress, self.state.now_ms, self.state.spinner_frame);
            children.push(Rc::new(RefCell::new(Text::with_padding(line, 0, 0))));
        }
        self.show_children(use_self, children);
    }

    /// The same children keep the container's render cache, so the rebuild repaints only the rows
    /// that changed.
    fn show_children(&mut self, use_self: bool, children: Vec<RenderedComponent>) {
        if use_self {
            if same_children(&self.self_render_container.children, &children) {
                return;
            }
            self.self_render_container.detach_all();
            for child in children {
                self.self_render_container.add_child(child);
            }
        } else {
            if same_children(&self.content_box.children, &children) {
                return;
            }
            self.content_box.detach_all();
            for child in children {
                self.content_box.add_child(child);
            }
        }
    }

    fn render_call(&mut self) -> Option<Rc<RefCell<dyn Component>>> {
        let tool_name = self.identity.tool_name.clone();
        let args = self.state.args.clone();
        let expanded = self.state.expanded;
        let theme = self.theme.clone();
        // Built only when shown: it serializes the whole arguments, which a streaming call grows on every delta.
        let fallback = move || -> Option<Rc<RefCell<dyn Component>>> {
            note_call_fallback();
            Some(create_tool_call_fallback_with_args(
                &tool_name, &args, expanded, &theme,
            ))
        };
        let Some(renderer) = self.get_call_renderer() else {
            return fallback();
        };
        let component = {
            let last = last_component(self.call_slot.as_ref());
            let context = self.context(last.as_ref());
            renderer.borrow_mut().render_call(&self.theme, &context)
        };
        match component {
            Some(component) => Some(show_component(
                &mut self.call_slot,
                component,
                Box::new(fallback),
            )),
            None => {
                self.call_slot = None;
                fallback()
            }
        }
    }

    fn render_result(&mut self) -> Option<Rc<RefCell<dyn Component>>> {
        let result = Rc::clone(self.state.result.as_ref()?);
        let tool_result = result.as_tool_result();
        let show_images = self.state.show_images;
        let theme = self.theme.clone();
        let fallback = move || -> Option<Rc<RefCell<dyn Component>>> {
            create_tool_result_fallback(Some(&result.as_tool_result()), show_images, &theme)
        };
        let Some(renderer) = self.get_call_renderer() else {
            return fallback();
        };
        let options = crate::tools::renderers::ToolRenderResultOptions {
            expanded: self.state.expanded,
            is_partial: self.state.is_partial,
        };
        let component = {
            let last = last_component(self.result_slot.as_ref());
            let context = self.context(last.as_ref());
            renderer
                .borrow_mut()
                .render_result(&tool_result, options, &self.theme, &context)
        };
        match component {
            Some(component) => Some(show_component(
                &mut self.result_slot,
                component,
                Box::new(fallback),
            )),
            None => {
                self.result_slot = None;
                fallback()
            }
        }
    }
}

impl Component for ToolExecutionRenderer {
    fn render(&mut self, width: usize) -> Vec<String> {
        if !self.has_renderer_definition() {
            return self.content_text.render(width);
        }
        if self.render_shell() == RenderShell::Own {
            self.self_render_container.render(width)
        } else {
            self.content_box.render(width)
        }
    }
    fn invalidate(&mut self) {
        self.content_box.invalidate();
        self.self_render_container.invalidate();
        self.content_text.invalidate();
    }
    fn dispose(&mut self) {
        self.content_box.dispose();
        self.self_render_container.dispose();
    }
}

pub fn is_error_result(result: &ToolResult) -> bool {
    result
        .details
        .as_ref()
        .and_then(|details| details.get("isError"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub fn title_color(theme: &Theme) -> String {
    theme.fg(ThemeColor::ToolTitle, "")
}

#[cfg(test)]
fn note_call_fallback() {
    fallback_meter::record_call_fallback();
}

#[cfg(not(test))]
fn note_call_fallback() {}

#[cfg(test)]
mod fallback_meter {
    use std::cell::Cell;

    thread_local! {
        static CALL_FALLBACKS: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn record_call_fallback() {
        CALL_FALLBACKS.with(|cell| cell.set(cell.get() + 1));
    }

    pub(super) fn take_call_fallbacks() -> usize {
        CALL_FALLBACKS.with(|cell| cell.take())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use maho_tools::definition::{RenderShell, ToolResult};
    use maho_tui::components::text::Text;
    use maho_tui::tui::Component;
    use maho_tui::utils::strip_terminal_sequences;
    use serde_json::{Value, json};

    use super::{ToolExecutionIdentity, ToolExecutionRenderer, fallback_meter};
    use crate::components::tool_execution::{
        ToolExecutionComponent, ToolExecutionOptions, ToolExecutionPresentation,
    };
    use crate::components::tool_execution_types::ToolExecutionRenderState;
    use crate::theme::{ColorMode, Theme};
    use crate::tools::renderers::{
        RenderedComponent, ToolRenderContext, ToolRenderResultOptions, ToolRenderers, same_children,
    };

    struct WorkingCallRenderers;

    impl ToolRenderers for WorkingCallRenderers {
        fn render_call(
            &mut self,
            _theme: &Theme,
            _context: &ToolRenderContext<'_>,
        ) -> Option<RenderedComponent> {
            Some(Rc::new(RefCell::new(Text::with_padding(
                "custom call",
                0,
                0,
            ))))
        }
        fn render_result(
            &mut self,
            _result: &ToolResult,
            _options: ToolRenderResultOptions,
            _theme: &Theme,
            _context: &ToolRenderContext<'_>,
        ) -> Option<RenderedComponent> {
            None
        }
    }

    struct ThrowingCall;

    impl Component for ThrowingCall {
        fn render(&mut self, _width: usize) -> Vec<String> {
            panic!("broken");
        }
        fn invalidate(&mut self) {}
    }

    struct ThrowingCallRenderers;

    impl ToolRenderers for ThrowingCallRenderers {
        fn render_call(
            &mut self,
            _theme: &Theme,
            _context: &ToolRenderContext<'_>,
        ) -> Option<RenderedComponent> {
            Some(Rc::new(RefCell::new(ThrowingCall)))
        }
        fn render_result(
            &mut self,
            _result: &ToolResult,
            _options: ToolRenderResultOptions,
            _theme: &Theme,
            _context: &ToolRenderContext<'_>,
        ) -> Option<RenderedComponent> {
            None
        }
    }

    fn card(renderers: Rc<RefCell<dyn ToolRenderers>>, args: Value) -> ToolExecutionComponent {
        ToolExecutionComponent::new(
            "custom_tool",
            "call-16922",
            args,
            ToolExecutionOptions {
                show_images: Some(false),
                image_width_cells: None,
            },
            Some(renderers),
            "/tmp/project",
            ToolExecutionPresentation::Classic,
            None,
            Theme::builtin("dark", ColorMode::Color256).expect("builtin theme"),
        )
    }

    #[test]
    fn streamed_argument_updates_do_not_build_the_call_fallback() {
        let _ = fallback_meter::take_call_fallbacks();
        let mut component = card(
            Rc::new(RefCell::new(WorkingCallRenderers)),
            json!({ "input": "a" }),
        );
        let mut rendered = String::new();
        for input in ["ab", "abc", "abcd"] {
            component.update_args(json!({ "input": input }));
            rendered = strip_terminal_sequences(&component.render(120).join("\n"));
        }
        assert_eq!(fallback_meter::take_call_fallbacks(), 0);
        assert!(rendered.contains("custom call"), "{rendered}");
    }

    struct FailsOnDemand(Rc<Cell<bool>>);

    impl Component for FailsOnDemand {
        fn render(&mut self, _width: usize) -> Vec<String> {
            assert!(!self.0.get(), "invalid render");
            vec!["custom call".to_owned()]
        }
    }

    struct KeptCallRenderers(RenderedComponent);

    impl ToolRenderers for KeptCallRenderers {
        fn render_call(
            &mut self,
            _theme: &Theme,
            _context: &ToolRenderContext<'_>,
        ) -> Option<RenderedComponent> {
            Some(Rc::clone(&self.0))
        }
        fn render_result(
            &mut self,
            _result: &ToolResult,
            _options: ToolRenderResultOptions,
            _theme: &Theme,
            _context: &ToolRenderContext<'_>,
        ) -> Option<RenderedComponent> {
            None
        }
    }

    #[test]
    fn a_kept_call_component_that_fails_falls_back_to_the_newest_arguments() {
        let failing = Rc::new(Cell::new(false));
        let mut component = card(
            Rc::new(RefCell::new(KeptCallRenderers(Rc::new(RefCell::new(
                FailsOnDemand(Rc::clone(&failing)),
            ))))),
            json!({ "value": "first" }),
        );
        assert!(component.render(120).join("\n").contains("custom call"));
        component.update_args(json!({ "value": "second" }));
        failing.set(true);
        let fallback = strip_terminal_sequences(&component.render(120).join("\n"));
        assert!(fallback.contains("second"), "{fallback}");
        assert!(!fallback.contains("first"), "{fallback}");

        // The failure dropped the boundary, so the next rebuild shows the component again.
        failing.set(false);
        component.update_args(json!({ "value": "third" }));
        assert!(component.render(120).join("\n").contains("custom call"));
    }

    #[test]
    fn a_streaming_rebuild_keeps_the_children_the_renderer_returned_last() {
        for (tool, deltas) in [
            (
                "write",
                [
                    json!({ "path": "a.rs", "content": "fn a() {}\n" }),
                    json!({ "path": "a.rs", "content": "fn a() {}\nfn b() {}\n" }),
                ],
            ),
            (
                "edit",
                [json!({ "path": "a.r" }), json!({ "path": "a.rs" })],
            ),
        ] {
            let state = |args: &Value| ToolExecutionRenderState {
                args: args.clone(),
                execution_started: false,
                args_complete: false,
                is_partial: true,
                expanded: false,
                show_images: false,
                spinner_frame: Some(0),
                result: None,
                is_error: false,
                now_ms: 0.0,
            };
            let mut renderer = ToolExecutionRenderer::new(
                ToolExecutionIdentity {
                    tool_name: tool.to_owned(),
                    tool_call_id: "call".to_owned(),
                    cwd: "/tmp/project".to_owned(),
                },
                state(&deltas[0]),
                None,
                Theme::builtin("dark", ColorMode::Color256).expect("builtin theme"),
                Rc::new(|| {}),
            );
            let children = |renderer: &ToolExecutionRenderer| {
                if renderer.render_shell() == RenderShell::Own {
                    renderer.self_render_container.children.clone()
                } else {
                    renderer.content_box.children.clone()
                }
            };
            renderer.update(state(&deltas[0]));
            let first = children(&renderer);
            assert_eq!(first.len(), 1, "{tool}");
            renderer.update(state(&deltas[1]));
            assert!(same_children(&first, &children(&renderer)), "{tool}");
            let rendered = strip_terminal_sequences(&renderer.render(80).join("\n"));
            assert!(rendered.contains("a.rs"), "{tool}: {rendered}");

            renderer.release_content();
            renderer.update(state(&deltas[1]));
            assert!(!same_children(&first, &children(&renderer)), "{tool}");
        }
    }

    #[test]
    fn a_renderer_that_fails_while_rendering_still_shows_the_arguments() {
        let _ = fallback_meter::take_call_fallbacks();
        let mut component = card(
            Rc::new(RefCell::new(ThrowingCallRenderers)),
            json!({ "input": "visible-arg" }),
        );
        let rendered = strip_terminal_sequences(&component.render(120).join("\n"));
        assert_eq!(fallback_meter::take_call_fallbacks(), 1);
        assert!(rendered.contains("visible-arg"), "{rendered}");
    }
}
