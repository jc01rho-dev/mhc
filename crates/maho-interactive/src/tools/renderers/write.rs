//! Port of `core/tools/renderers/write.ts`.
use std::cell::RefCell;
use std::rc::Rc;

use maho_tools::definition::ToolResult;
use maho_tui::components::text::Text;
use maho_tui::tui::Container;
use serde_json::Value;

use super::{RenderedComponent, ToolRenderContext, ToolRenderResultOptions, ToolRenderers};
use crate::components::keybinding_hints::key_hint;
use crate::components::write_result::format_write_result;
use crate::theme::{Theme, ThemeColor};
use crate::tools::diff_render::render_tool_diff;
use crate::tools::render_utils::{
    normalize_display_text, render_tool_path, replace_tabs, str_value,
};

const WRITE_PARTIAL_FULL_HIGHLIGHT_LINES: usize = 50;

#[derive(Clone, Debug)]
pub struct WriteHighlightCache {
    raw_path: Option<String>,
    lang: &'static str,
    /// The theme every highlighted line was styled with; another active theme rebuilds the cache.
    theme_identity: usize,
    raw_content: String,
    normalized_lines: Vec<String>,
    highlighted_lines: Vec<String>,
}

fn highlight_single_line(line: &str, lang: &str, theme: &Theme) -> String {
    crate::theme::highlight_code(theme, line, Some(lang))
        .first()
        .cloned()
        .unwrap_or_default()
}

fn refresh_write_highlight_prefix(cache: &mut WriteHighlightCache, theme: &Theme) {
    let prefix_count = WRITE_PARTIAL_FULL_HIGHLIGHT_LINES.min(cache.normalized_lines.len());
    if prefix_count == 0 {
        return;
    }
    let prefix_source = cache.normalized_lines[..prefix_count].join("\n");
    let prefix_highlighted = crate::theme::highlight_code(theme, &prefix_source, Some(cache.lang));
    for index in 0..prefix_count {
        cache.highlighted_lines[index] =
            prefix_highlighted.get(index).cloned().unwrap_or_else(|| {
                highlight_single_line(
                    cache.normalized_lines.get(index).map_or("", String::as_str),
                    cache.lang,
                    theme,
                )
            });
    }
}

fn rebuild_write_highlight_cache_full(
    raw_path: Option<&str>,
    file_content: &str,
    theme: &Theme,
) -> Option<WriteHighlightCache> {
    let lang = raw_path.and_then(crate::theme::get_language_from_path)?;
    let display_content = normalize_display_text(file_content);
    let normalized = replace_tabs(&display_content);
    Some(WriteHighlightCache {
        raw_path: raw_path.map(str::to_owned),
        lang,
        theme_identity: theme.identity(),
        raw_content: file_content.to_owned(),
        normalized_lines: normalized.split('\n').map(str::to_owned).collect(),
        highlighted_lines: crate::theme::highlight_code(theme, &normalized, Some(lang)),
    })
}

fn update_write_highlight_cache_incremental(
    cache: Option<WriteHighlightCache>,
    raw_path: Option<&str>,
    file_content: &str,
    theme: &Theme,
) -> Option<WriteHighlightCache> {
    let lang = raw_path.and_then(crate::theme::get_language_from_path)?;
    let Some(mut cache) = cache else {
        return rebuild_write_highlight_cache_full(raw_path, file_content, theme);
    };
    if cache.lang != lang
        || cache.raw_path.as_deref() != raw_path
        || cache.theme_identity != theme.identity()
    {
        return rebuild_write_highlight_cache_full(raw_path, file_content, theme);
    }
    if !file_content.starts_with(&cache.raw_content) {
        return rebuild_write_highlight_cache_full(raw_path, file_content, theme);
    }
    if file_content.len() == cache.raw_content.len() {
        return Some(cache);
    }

    let delta_raw = &file_content[cache.raw_content.len()..];
    let delta_display = normalize_display_text(delta_raw);
    let delta_normalized = replace_tabs(&delta_display);
    cache.raw_content.push_str(delta_raw);
    if cache.normalized_lines.is_empty() {
        cache.normalized_lines.push(String::new());
        cache.highlighted_lines.push(String::new());
    }

    let segments: Vec<&str> = delta_normalized.split('\n').collect();
    let last_index = cache.normalized_lines.len() - 1;
    cache.normalized_lines[last_index].push_str(segments[0]);
    cache.highlighted_lines[last_index] =
        highlight_single_line(&cache.normalized_lines[last_index], cache.lang, theme);
    for segment in segments.iter().skip(1) {
        cache.normalized_lines.push((*segment).to_owned());
        cache
            .highlighted_lines
            .push(highlight_single_line(segment, cache.lang, theme));
    }
    // PERF-DIVERGENCE(senpi core/tools/renderers/write.ts): upstream re-highlights the first 50 lines on every delta; this port skips that when the delta only touched lines at index >= 50, since the prefix cannot change then. Output is identical.
    if last_index < WRITE_PARTIAL_FULL_HIGHLIGHT_LINES {
        refresh_write_highlight_prefix(&mut cache, theme);
    }
    Some(cache)
}

fn trim_trailing_empty_lines(lines: &mut Vec<String>) {
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
}

fn generate_added_content_diff(content: &str, visible_line_count: usize) -> String {
    let mut visible_lines: Vec<String> = content.split('\n').map(str::to_owned).collect();
    trim_trailing_empty_lines(&mut visible_lines);
    let line_num_width = visible_lines.len().max(1).to_string().len();
    let mut output: Vec<String> = Vec::new();
    for (index, line) in visible_lines.iter().take(visible_line_count).enumerate() {
        output.push(format!(
            "+{:>width$} {}",
            index + 1,
            line,
            width = line_num_width
        ));
    }
    if visible_lines.len() > visible_line_count {
        output.push(format!(" {:>width$} ...", "", width = line_num_width));
    }
    output.join("\n")
}

fn format_write_call(
    args: Option<&Value>,
    options: ToolRenderResultOptions,
    args_complete: bool,
    theme: &Theme,
    cache: Option<&WriteHighlightCache>,
    cwd: &str,
) -> String {
    let raw_path = args
        .and_then(|args| str_value(args.get("file_path").or_else(|| args.get("path"))))
        .flatten();
    let file_content = args
        .and_then(|args| str_value(args.get("content")))
        .flatten();
    let path_display = render_tool_path(raw_path.clone(), theme, cwd, None);
    let mut text = format!(
        "{} {path_display}",
        theme.fg(ThemeColor::ToolTitle, &theme.bold("write"))
    );

    match &file_content {
        None => {
            text += &format!(
                "\n\n{}",
                theme.fg(ThemeColor::Error, "[invalid content arg - expected string]")
            )
        }
        Some(content) if !content.is_empty() => {
            let lang = raw_path
                .as_deref()
                .and_then(crate::theme::get_language_from_path);
            let normalized_content = replace_tabs(&normalize_display_text(content));
            // Line count after trimming trailing empty lines, without materializing every line.
            let total_lines = normalized_content
                .split('\n')
                .enumerate()
                .filter(|(_, line)| !line.is_empty())
                .last()
                .map_or(0, |(index, _)| index + 1);
            let max_lines = if options.expanded { total_lines } else { 10 };
            let remaining = total_lines.saturating_sub(max_lines);
            if args_complete {
                text += &format!(
                    "\n\n{}",
                    render_tool_diff(
                        &generate_added_content_diff(&normalized_content, max_lines),
                        raw_path.as_deref(),
                        theme
                    )
                );
            } else {
                let shown: Vec<String> = match (lang, cache) {
                    (Some(_), Some(cache)) => cache
                        .highlighted_lines
                        .iter()
                        .take(max_lines)
                        .cloned()
                        .collect(),
                    (Some(_), None) => {
                        crate::theme::highlight_code(theme, &normalized_content, lang)
                            .into_iter()
                            .take(max_lines)
                            .collect()
                    }
                    (None, _) => normalized_content
                        .split('\n')
                        .take(max_lines.min(total_lines))
                        .map(|line| theme.fg(ThemeColor::ToolOutput, line))
                        .collect(),
                };
                text += &format!("\n\n{}", shown.join("\n"));
            }
            if remaining > 0 {
                text += &format!(
                    "{} {}{}",
                    theme.fg(
                        ThemeColor::Muted,
                        &format!("\n... ({remaining} more lines, {total_lines} total,")
                    ),
                    key_hint("app.tools.expand", "to expand", theme),
                    theme.fg(ThemeColor::Muted, ")")
                );
            }
        }
        Some(_) => {}
    }
    text
}

#[derive(Default)]
pub struct WriteRenderers {
    cache: Option<WriteHighlightCache>,
}

impl ToolRenderers for WriteRenderers {
    fn is_built_in(&self) -> bool {
        true
    }
    fn render_call(
        &mut self,
        theme: &Theme,
        context: &ToolRenderContext<'_>,
    ) -> Option<RenderedComponent> {
        let raw_path = context
            .args
            .get("file_path")
            .or_else(|| context.args.get("path"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let file_content = str_value(context.args.get("content")).flatten();
        // Complete arguments render through the diff view, which reads no streaming highlight cache.
        self.cache = match &file_content {
            Some(content) if !context.args_complete => update_write_highlight_cache_incremental(
                self.cache.take(),
                raw_path.as_deref(),
                content,
                theme,
            ),
            _ => None,
        };
        let text = format_write_call(
            Some(context.args),
            ToolRenderResultOptions {
                expanded: context.expanded,
                is_partial: context.is_partial,
            },
            context.args_complete,
            theme,
            self.cache.as_ref(),
            context.cwd,
        );
        Some(Rc::new(RefCell::new(Text::with_padding(text, 0, 0))))
    }

    fn render_result(
        &mut self,
        result: &ToolResult,
        _options: ToolRenderResultOptions,
        theme: &Theme,
        context: &ToolRenderContext<'_>,
    ) -> Option<RenderedComponent> {
        let output = format_write_result(result, context.is_error, theme);
        let mut component = Container::new();
        if let Some(output) = output {
            component.add_child(Rc::new(RefCell::new(Text::with_padding(output, 0, 0))));
        }
        Some(Rc::new(RefCell::new(component)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ColorMode, Theme};
    use maho_tui::tui::Component;

    fn context<'a>(args: &'a Value, args_complete: bool) -> ToolRenderContext<'a> {
        ToolRenderContext {
            args,
            tool_call_id: "call-1",
            cwd: "/tmp",
            execution_started: false,
            args_complete,
            is_partial: true,
            expanded: false,
            show_images: false,
            is_error: false,
            has_result: false,
            spinner_frame: None,
            now_ms: 0.0,
            invalidate: Rc::new(|| {}),
        }
    }

    fn render_text(component: &RenderedComponent) -> String {
        component.borrow_mut().render(80).join("\n")
    }

    #[test]
    fn the_streaming_cache_keeps_the_theme_it_was_built_with() {
        let dark = Theme::builtin("dark", ColorMode::Color256).expect("dark theme");
        let light = Theme::builtin("light", ColorMode::Color256).expect("light theme");
        let dark_cache =
            update_write_highlight_cache_incremental(None, Some("src/a.rs"), "fn a() {}\\n", &dark)
                .expect("cache");
        assert_eq!(dark_cache.theme_identity, dark.identity());
        // The same content under another theme is re-highlighted rather than kept.
        let light_cache = update_write_highlight_cache_incremental(
            Some(dark_cache.clone()),
            Some("src/a.rs"),
            "fn a() {}\\n",
            &light,
        )
        .expect("cache");
        assert_eq!(light_cache.theme_identity, light.identity());
        assert_ne!(
            light_cache.highlighted_lines, dark_cache.highlighted_lines,
            "the old theme colors are dropped, not reused"
        );
        // Growing content under the matching theme extends the rebuilt lines.
        let grown = update_write_highlight_cache_incremental(
            Some(light_cache.clone()),
            Some("src/a.rs"),
            "fn a() {}\\nfn b() {}\\n",
            &light,
        )
        .expect("cache");
        assert_eq!(grown.theme_identity, light.identity());
        assert_eq!(
            grown.highlighted_lines.len(),
            light_cache.highlighted_lines.len() + 1,
            "the delta adds exactly the new line to the rebuilt lines"
        );
        assert_eq!(
            grown.highlighted_lines[0], light_cache.highlighted_lines[0],
            "an untouched line keeps the rebuilt theme colors"
        );
    }

    #[test]
    fn switching_the_theme_rebuilds_the_streaming_highlight_cache() {
        let dark = Theme::builtin("dark", ColorMode::Color256).expect("dark theme");
        let light = Theme::builtin("light", ColorMode::Color256).expect("light theme");
        let args = serde_json::json!({"file_path": "src/a.rs", "content": "fn a() {}\n"});
        let mut renderer = WriteRenderers::default();
        let dark_component = renderer
            .render_call(&dark, &context(&args, false))
            .expect("call");
        let dark_cache = renderer.cache.as_ref().expect("streaming cache");
        assert_eq!(dark_cache.theme_identity, dark.identity());
        let dark_lines = dark_cache.highlighted_lines.clone();
        assert!(!render_text(&dark_component).is_empty());

        let light_component = renderer
            .render_call(&light, &context(&args, false))
            .expect("call");
        let light_cache = renderer.cache.as_ref().expect("streaming cache");
        assert_eq!(light_cache.theme_identity, light.identity());
        assert_ne!(
            light_cache.highlighted_lines, dark_lines,
            "another theme re-highlights the streaming lines instead of reusing the old colors"
        );
        assert!(!render_text(&light_component).is_empty());
    }

    #[test]
    fn complete_arguments_drop_the_streaming_highlight_cache_and_render_the_diff() {
        let dark = Theme::builtin("dark", ColorMode::Color256).expect("dark theme");
        let args = serde_json::json!({"file_path": "src/a.rs", "content": "fn a() {}\n"});
        let mut renderer = WriteRenderers::default();
        let _ = renderer
            .render_call(&dark, &context(&args, false))
            .expect("call");
        assert!(
            renderer.cache.is_some(),
            "streaming arguments keep the highlight cache"
        );

        let complete = renderer
            .render_call(&dark, &context(&args, true))
            .expect("call");
        assert!(
            renderer.cache.is_none(),
            "complete arguments drop the streaming highlight cache"
        );
        let text = maho_tui::utils::strip_terminal_sequences(&render_text(&complete));
        assert!(
            text.contains("1 fn a() {}"),
            "the complete call renders through the diff view: {text:?}"
        );
    }
}
