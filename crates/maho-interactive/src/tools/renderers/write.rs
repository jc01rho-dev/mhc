//! Port of `core/tools/renderers/write.ts`.
use std::cell::RefCell;
use std::rc::Rc;

use maho_tools::definition::ToolResult;
use maho_tui::components::text::Text;
use maho_tui::tui::Container;
use serde_json::Value;

use super::{
    RenderedComponent, ToolRenderContext, ToolRenderResultOptions, ToolRenderers, update_or_create,
};
use crate::components::keybinding_hints::key_hint;
use crate::components::write_result::format_write_result;
use crate::theme::{Theme, ThemeColor};
use crate::tools::diff_render::render_tool_diff;
use crate::tools::render_utils::{
    normalize_display_text, render_tool_path, replace_tabs, str_value,
};

const WRITE_PARTIAL_FULL_HIGHLIGHT_LINES: usize = 50;

/// Streamed content kept line by line, so a delta normalizes and styles only the lines it changed.
/// Normalizing drops `\r` and expands tabs one character at a time, so a normalized delta appended
/// to the kept lines equals the whole content normalized.
#[derive(Clone, Debug)]
pub struct WriteStreamCache {
    raw_path: Option<String>,
    lang: Option<&'static str>,
    /// The theme every styled line was made with; another active theme rebuilds the cache.
    theme_identity: usize,
    raw_content: String,
    normalized_lines: Vec<String>,
    styled_lines: Vec<String>,
    /// Whether a delta highlighted the first lines as one block since the cache was built.
    prefix_highlighted: bool,
    /// The lines up to the last one with text.
    text_lines: usize,
}

fn highlight_single_line(line: &str, lang: &str, theme: &Theme) -> String {
    crate::theme::highlight_code(theme, line, Some(lang))
        .first()
        .cloned()
        .unwrap_or_default()
}

fn refresh_write_highlight_prefix(cache: &mut WriteStreamCache, lang: &str, theme: &Theme) {
    let prefix_count = WRITE_PARTIAL_FULL_HIGHLIGHT_LINES.min(cache.normalized_lines.len());
    let prefix_source = cache.normalized_lines[..prefix_count].join("\n");
    let prefix_highlighted = crate::theme::highlight_code(theme, &prefix_source, Some(lang));
    for index in 0..prefix_count {
        cache.styled_lines[index] = prefix_highlighted.get(index).cloned().unwrap_or_else(|| {
            highlight_single_line(
                cache.normalized_lines.get(index).map_or("", String::as_str),
                lang,
                theme,
            )
        });
    }
    cache.prefix_highlighted = true;
}

fn build_write_stream_cache(
    raw_path: Option<&str>,
    file_content: &str,
    theme: &Theme,
) -> WriteStreamCache {
    let lang = raw_path.and_then(crate::theme::get_language_from_path);
    let normalized = replace_tabs(&normalize_display_text(file_content));
    let normalized_lines: Vec<String> = normalized.split('\n').map(str::to_owned).collect();
    let styled_lines = match lang {
        Some(_) => crate::theme::highlight_code(theme, &normalized, lang),
        None => normalized_lines
            .iter()
            .map(|line| theme.fg(ThemeColor::ToolOutput, line))
            .collect(),
    };
    WriteStreamCache {
        raw_path: raw_path.map(str::to_owned),
        lang,
        theme_identity: theme.identity(),
        raw_content: file_content.to_owned(),
        text_lines: text_line_count(&normalized),
        normalized_lines,
        styled_lines,
        prefix_highlighted: false,
    }
}

fn update_write_stream_cache(
    cache: Option<WriteStreamCache>,
    raw_path: Option<&str>,
    file_content: &str,
    theme: &Theme,
) -> WriteStreamCache {
    let Some(mut cache) = cache.filter(|cache| {
        cache.raw_path.as_deref() == raw_path
            && cache.theme_identity == theme.identity()
            && file_content.starts_with(&cache.raw_content)
    }) else {
        return build_write_stream_cache(raw_path, file_content, theme);
    };
    let delta = &file_content[cache.raw_content.len()..];
    if delta.is_empty() {
        return cache;
    }

    let normalized = replace_tabs(&normalize_display_text(delta));
    cache.raw_content.push_str(delta);
    let last_index = cache.normalized_lines.len() - 1;
    let mut segments = normalized.split('\n');
    cache.normalized_lines[last_index].push_str(segments.next().unwrap_or_default());
    cache.normalized_lines.extend(segments.map(str::to_owned));
    cache
        .styled_lines
        .resize(cache.normalized_lines.len(), String::new());
    // Only lines from `last_index` on changed. A delta that reaches the prefix highlights it again as
    // one block, which restyles every line in it; a prefix that ends before `last_index` stays as
    // the last delta highlighted it.
    let prefix_lang = cache
        .lang
        .filter(|_| last_index < WRITE_PARTIAL_FULL_HIGHLIGHT_LINES || !cache.prefix_highlighted);
    for (index, line) in cache.normalized_lines.iter().enumerate().skip(last_index) {
        if prefix_lang.is_none() || index >= WRITE_PARTIAL_FULL_HIGHLIGHT_LINES {
            cache.styled_lines[index] = match cache.lang {
                Some(lang) => highlight_single_line(line, lang, theme),
                None => theme.fg(ThemeColor::ToolOutput, line),
            };
        }
        if !line.is_empty() {
            cache.text_lines = index + 1;
        }
    }
    if let Some(lang) = prefix_lang {
        refresh_write_highlight_prefix(&mut cache, lang, theme);
    }
    cache
}

/// The line count of `content` after trimming trailing empty lines.
fn text_line_count(content: &str) -> usize {
    content
        .split('\n')
        .enumerate()
        .filter(|(_, line)| !line.is_empty())
        .last()
        .map_or(0, |(index, _)| index + 1)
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

/// `stream` holds the lines of content that is still streaming; complete content renders as the diff
/// view.
fn format_write_call(
    args: Option<&Value>,
    options: ToolRenderResultOptions,
    theme: &Theme,
    stream: Option<&WriteStreamCache>,
    cwd: &str,
) -> String {
    let raw_path = args
        .and_then(|args| str_value(args.get("file_path").or_else(|| args.get("path"))))
        .flatten();
    let file_content = args
        .and_then(|args| str_value(args.get("content")))
        .flatten();
    let title = format!(
        "{} {}",
        theme.fg(ThemeColor::ToolTitle, &theme.bold("write")),
        render_tool_path(raw_path.clone(), theme, cwd, None)
    );
    let Some(file_content) = file_content else {
        return format!(
            "{title}\n\n{}",
            theme.fg(ThemeColor::Error, "[invalid content arg - expected string]")
        );
    };
    if file_content.is_empty() {
        return title;
    }

    let (total_lines, max_lines, body) = match stream {
        Some(stream) => {
            let total_lines = stream.text_lines;
            let max_lines = if options.expanded { total_lines } else { 10 };
            // Highlighted lines keep the trailing empty lines that fall within the first ten; plain
            // lines are trimmed first.
            let shown = match stream.lang {
                Some(_) => max_lines,
                None => max_lines.min(total_lines),
            };
            let shown = shown.min(stream.styled_lines.len());
            (
                total_lines,
                max_lines,
                stream.styled_lines[..shown].join("\n"),
            )
        }
        None => {
            let normalized_content = replace_tabs(&normalize_display_text(&file_content));
            let total_lines = text_line_count(&normalized_content);
            let max_lines = if options.expanded { total_lines } else { 10 };
            let body = render_tool_diff(
                &generate_added_content_diff(&normalized_content, max_lines),
                raw_path.as_deref(),
                theme,
            );
            (total_lines, max_lines, body)
        }
    };
    let remaining = total_lines.saturating_sub(max_lines);
    if remaining == 0 {
        return format!("{title}\n\n{body}");
    }
    format!(
        "{title}\n\n{body}{} {}{}",
        theme.fg(
            ThemeColor::Muted,
            &format!("\n... ({remaining} more lines, {total_lines} total,")
        ),
        key_hint("app.tools.expand", "to expand", theme),
        theme.fg(ThemeColor::Muted, ")")
    )
}

#[derive(Default)]
pub struct WriteRenderers {
    stream: Option<WriteStreamCache>,
}

impl ToolRenderers for WriteRenderers {
    fn is_built_in(&self) -> bool {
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
        let raw_path = context
            .args
            .get("file_path")
            .or_else(|| context.args.get("path"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let file_content = str_value(context.args.get("content")).flatten();
        // Complete arguments render through the diff view, which reads no streamed lines.
        self.stream = match &file_content {
            Some(content) if !context.args_complete => Some(update_write_stream_cache(
                self.stream.take(),
                raw_path.as_deref(),
                content,
                theme,
            )),
            _ => None,
        };
        let text = format_write_call(
            Some(context.args),
            ToolRenderResultOptions {
                expanded: context.expanded,
                is_partial: context.is_partial,
            },
            theme,
            self.stream.as_ref(),
            context.cwd,
        );
        Some(update_or_create(
            context.last_component,
            || Text::with_padding("", 0, 0),
            |component: &mut Text| component.set_text(text),
        ))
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
            last_component: None,
        }
    }

    fn render_text(component: &RenderedComponent) -> String {
        component.borrow_mut().render(80).join("\n")
    }

    #[test]
    fn the_streaming_cache_keeps_the_theme_it_was_built_with() {
        let dark = Theme::builtin("dark", ColorMode::Color256).expect("dark theme");
        let light = Theme::builtin("light", ColorMode::Color256).expect("light theme");
        let dark_cache = update_write_stream_cache(None, Some("src/a.rs"), "fn a() {}\n", &dark);
        assert_eq!(dark_cache.theme_identity, dark.identity());
        // The same content under another theme is re-highlighted rather than kept.
        let light_cache = update_write_stream_cache(
            Some(dark_cache.clone()),
            Some("src/a.rs"),
            "fn a() {}\n",
            &light,
        );
        assert_eq!(light_cache.theme_identity, light.identity());
        assert_ne!(
            light_cache.styled_lines, dark_cache.styled_lines,
            "the old theme colors are dropped, not reused"
        );
        // Growing content under the matching theme extends the rebuilt lines.
        let grown = update_write_stream_cache(
            Some(light_cache.clone()),
            Some("src/a.rs"),
            "fn a() {}\nfn b() {}\n",
            &light,
        );
        assert_eq!(grown.theme_identity, light.identity());
        assert_eq!(
            grown.styled_lines.len(),
            light_cache.styled_lines.len() + 1,
            "the delta adds exactly the new line to the rebuilt lines"
        );
        assert_eq!(
            grown.styled_lines[0], light_cache.styled_lines[0],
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
        let dark_cache = renderer.stream.as_ref().expect("streaming cache");
        assert_eq!(dark_cache.theme_identity, dark.identity());
        let dark_lines = dark_cache.styled_lines.clone();
        assert!(!render_text(&dark_component).is_empty());

        let light_component = renderer
            .render_call(&light, &context(&args, false))
            .expect("call");
        let light_cache = renderer.stream.as_ref().expect("streaming cache");
        assert_eq!(light_cache.theme_identity, light.identity());
        assert_ne!(
            light_cache.styled_lines, dark_lines,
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
            renderer.stream.is_some(),
            "streaming arguments keep the highlight cache"
        );

        let complete = renderer
            .render_call(&dark, &context(&args, true))
            .expect("call");
        assert!(
            renderer.stream.is_none(),
            "complete arguments drop the streaming highlight cache"
        );
        let text = maho_tui::utils::strip_terminal_sequences(&render_text(&complete));
        assert!(
            text.contains("1 fn a() {}"),
            "the complete call renders through the diff view: {text:?}"
        );
    }

    #[test]
    fn streamed_lines_styled_by_another_theme_are_styled_again_in_the_kept_component() {
        let dark = Theme::builtin("dark", ColorMode::Color256).expect("dark theme");
        let light = Theme::builtin("light", ColorMode::Color256).expect("light theme");
        let content = (0..12)
            .map(|index| format!("plain line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let partial = serde_json::json!({"path": "notes.txt", "content": &content[..90]});
        let whole = serde_json::json!({"path": "notes.txt", "content": content});
        let mut renderer = WriteRenderers::default();
        let styled_light = renderer
            .render_call(&light, &context(&partial, false))
            .expect("call");
        let kept = renderer
            .render_call(
                &dark,
                &ToolRenderContext {
                    last_component: Some(&styled_light),
                    ..context(&whole, false)
                },
            )
            .expect("call");
        assert!(Rc::ptr_eq(&kept, &styled_light));
        let fresh = WriteRenderers::default()
            .render_call(&dark, &context(&whole, false))
            .expect("call");
        assert_eq!(render_text(&kept), render_text(&fresh));
    }
}
