//! Port of `core/tools/diff-render.ts`.
use std::sync::{LazyLock, Mutex};

use maho_tui::bounded_cache::{BoundedCache, BoundedCacheOptions};

use crate::jsdiff::diff_words;
use crate::theme::{
    Theme, ThemeBg, ThemeColor, get_language_from_path, highlight_code, supports_language,
};

type HighlightContent = Box<dyn Fn(&str) -> String>;

/// Highlighted line contents by language and content. A tool card renders its whole diff again on
/// every rebuild (expand toggle, invalidation, execution start, result), and highlighting each
/// line was most of that cost. Highlighting styles with the active theme, so the cache empties
/// whenever another theme instance becomes active. The theme identity and the cache share one
/// lock so a parallel render under another theme can never mix its lines into the cache.
struct HighlightCache {
    theme_identity: Option<usize>,
    entries: BoundedCache<String, String>,
}

static HIGHLIGHTED_CONTENTS: LazyLock<Mutex<HighlightCache>> = LazyLock::new(|| {
    Mutex::new(HighlightCache {
        theme_identity: None,
        entries: BoundedCache::new(BoundedCacheOptions {
            name: "tool-diff.highlight".into(),
            max_entries: 16_384,
            max_bytes: 8 * 1024 * 1024,
            max_entry_bytes: None,
            ttl: None,
            size_of: |key: &String, value: &String| (key.len() + value.len()) * 2,
            same_value: |_, _| false,
            on_evict: None,
        }),
    })
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffKind {
    Added,
    Removed,
    Context,
    Meta,
}

#[derive(Clone, Debug)]
pub struct RenderableDiffLine {
    pub kind: DiffKind,
    pub content: String,
    pub line_number: String,
    pub sign: char,
    pub text: String,
}

fn parse_renderable_diff_line(line: &str) -> RenderableDiffLine {
    // ECMAScript whitespace excludes U+0085 and includes U+FEFF, unlike Rust's \s.
    static LINE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        #[expect(clippy::expect_used, reason = "the upstream diff-line grammar is a valid static regex")]
        regex::Regex::new(
            r"\A([+\- ])([\t-\r \x{00A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]*[0-9]*)[\t-\r \x{00A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]([^\r\n\x{2028}\x{2029}]*)\z",
        ).expect("static diff-line grammar")
    });
    let meta = || RenderableDiffLine {
        kind: DiffKind::Meta,
        content: String::new(),
        line_number: String::new(),
        sign: ' ',
        text: line.to_owned(),
    };
    // PERF-DIVERGENCE(senpi tools/diff-render.ts): upstream runs the diff-line regex on every line; this port skips it for lines whose first char is not '+', '-' or ' ' (the regex requires one there), going straight to Meta. Output is identical.
    if !line.starts_with(['+', '-', ' ']) {
        return meta();
    }
    let Some(captures) = LINE.captures(line) else {
        return meta();
    };
    let Some(sign) = captures[1].chars().next() else {
        return meta();
    };
    let line_number = &captures[2];
    let content = captures[3].to_owned();
    let kind = match sign {
        '+' => DiffKind::Added,
        '-' => DiffKind::Removed,
        _ => DiffKind::Context,
    };
    RenderableDiffLine {
        kind,
        content,
        line_number: line_number.to_owned(),
        sign,
        text: String::new(),
    }
}

fn replace_tabs(text: &str) -> String {
    text.replace('\t', "   ")
}

fn highlight_plain_content(plain_content: &str, language: Option<&str>, theme: &Theme) -> String {
    highlight_code(theme, plain_content, language)
        .first()
        .cloned()
        .unwrap_or_else(|| plain_content.to_owned())
}

/// Highlights the contents of one diff, resolving its language and the cache's theme once.
fn content_highlighter(file_path: Option<&str>, theme: &Theme) -> HighlightContent {
    let Some(language) = file_path.and_then(get_language_from_path) else {
        return Box::new(replace_tabs);
    };
    let identity = theme.identity();
    // An unsupported language renders in one plain style, so every such language shares the empty prefix.
    let key_prefix = if supports_language(language) {
        format!("{language}\0")
    } else {
        "\0".to_owned()
    };
    let theme = theme.clone();
    let language = Some(language);
    Box::new(move |content: &str| {
        let plain_content = replace_tabs(content);
        let key = format!("{key_prefix}{plain_content}");
        {
            let mut cache = HIGHLIGHTED_CONTENTS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.theme_identity != Some(identity) {
                cache.entries.clear();
                cache.theme_identity = Some(identity);
            }
            if let Some(cached) = cache.entries.get(&key) {
                return cached.clone();
            }
        }
        let highlighted = highlight_plain_content(&plain_content, language, &theme);
        {
            let mut cache = HIGHLIGHTED_CONTENTS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Another theme switched the cache while this line was highlighting: its colors are not
            // this theme's, so only a matching cache stores the result.
            if cache.theme_identity == Some(identity) {
                cache.entries.set(key, highlighted.clone());
            }
        }
        highlighted
    })
}

fn render_inline_diff(old_content: &str, new_content: &str, theme: &Theme) -> (String, String) {
    let parts = diff_words(&replace_tabs(old_content), &replace_tabs(new_content));
    let mut added = String::new();
    let mut removed = String::new();
    let mut first_added = true;
    let mut first_removed = true;

    for part in parts {
        if part.added {
            let mut value = part.value;
            if first_added {
                let leading = leading_whitespace(&value);
                added.push_str(&leading);
                value = value[leading.len()..].to_owned();
                first_added = false;
            }
            if !value.is_empty() {
                added.push_str(&theme.inverse(&value));
            }
            continue;
        }
        if part.removed {
            let mut value = part.value;
            if first_removed {
                let leading = leading_whitespace(&value);
                removed.push_str(&leading);
                value = value[leading.len()..].to_owned();
                first_removed = false;
            }
            if !value.is_empty() {
                removed.push_str(&theme.inverse(&value));
            }
            continue;
        }
        added.push_str(&part.value);
        removed.push_str(&part.value);
    }

    (added, removed)
}

fn leading_whitespace(text: &str) -> String {
    text.chars().take_while(|c| c.is_whitespace()).collect()
}

fn render_tool_diff_line(
    line: &RenderableDiffLine,
    highlight: &HighlightContent,
    theme: &Theme,
    content_override: Option<&str>,
) -> String {
    let line_number = theme.fg(ThemeColor::Muted, &line.line_number);
    if line.kind == DiffKind::Context {
        return format!(
            "{}{} {}",
            theme.fg(ThemeColor::ToolDiffContext, &line.sign.to_string()),
            line_number,
            highlight(&line.content)
        );
    }

    let diff_color = if line.kind == DiffKind::Added {
        ThemeColor::ToolDiffAdded
    } else {
        ThemeColor::ToolDiffRemoved
    };
    let background = if line.kind == DiffKind::Added {
        ThemeBg::ToolSuccessBg
    } else {
        ThemeBg::ToolErrorBg
    };
    let content = match content_override {
        None => highlight(&line.content),
        Some(override_content) => theme.fg(diff_color, &replace_tabs(override_content)),
    };
    let rendered = format!(
        "{}{} {}",
        theme.fg(diff_color, &line.sign.to_string()),
        line_number,
        content
    );
    theme.bg(background, &rendered)
}

pub fn count_diff_changes(diff_text: &str) -> (usize, usize) {
    let mut added = 0;
    let mut removed = 0;
    for line in diff_text.split('\n') {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
    }
    (added, removed)
}

pub fn render_tool_diff(diff_text: &str, file_path: Option<&str>, theme: &Theme) -> String {
    let highlight = content_highlighter(file_path, theme);
    let parsed_lines: Vec<RenderableDiffLine> = diff_text
        .split('\n')
        .map(parse_renderable_diff_line)
        .collect();
    let mut rendered: Vec<String> = Vec::new();
    let mut index = 0;

    while index < parsed_lines.len() {
        let line = &parsed_lines[index];
        if line.kind != DiffKind::Removed {
            rendered.push(if line.kind == DiffKind::Meta {
                theme.fg(ThemeColor::ToolDiffContext, &line.text)
            } else {
                render_tool_diff_line(line, &highlight, theme, None)
            });
            index += 1;
            continue;
        }

        let mut removed_lines: Vec<&RenderableDiffLine> = Vec::new();
        while parsed_lines
            .get(index)
            .is_some_and(|line| line.kind == DiffKind::Removed)
        {
            if let Some(line) = parsed_lines.get(index) {
                removed_lines.push(line);
            }
            index += 1;
        }

        let mut added_lines: Vec<&RenderableDiffLine> = Vec::new();
        while parsed_lines
            .get(index)
            .is_some_and(|line| line.kind == DiffKind::Added)
        {
            if let Some(line) = parsed_lines.get(index) {
                added_lines.push(line);
            }
            index += 1;
        }

        let paired_count = removed_lines.len().min(added_lines.len());
        for pair_index in 0..paired_count {
            let removed_line = removed_lines[pair_index];
            let added_line = added_lines[pair_index];
            let (added, removed) =
                render_inline_diff(&removed_line.content, &added_line.content, theme);
            rendered.push(render_tool_diff_line(
                removed_line,
                &highlight,
                theme,
                Some(&removed),
            ));
            rendered.push(render_tool_diff_line(
                added_line,
                &highlight,
                theme,
                Some(&added),
            ));
        }

        for removed_line in removed_lines.iter().skip(paired_count) {
            rendered.push(render_tool_diff_line(removed_line, &highlight, theme, None));
        }
        for added_line in added_lines.iter().skip(paired_count) {
            rendered.push(render_tool_diff_line(added_line, &highlight, theme, None));
        }
    }

    rendered.join("\n")
}

#[cfg(test)]
mod tests {
    use super::{DiffKind, count_diff_changes, parse_renderable_diff_line};

    #[test]
    fn counts_changed_lines_without_diff_headers() {
        assert_eq!(
            count_diff_changes("--- old\n+++ new\n-removed\n+added\n context"),
            (1, 1)
        );
    }

    #[test]
    fn parses_padded_line_numbers_without_consuming_source_indentation() {
        for (line, kind, number, content) in [
            ("+ 9 code", DiffKind::Added, " 9", "code"),
            ("-  10   old", DiffKind::Removed, "  10", "  old"),
            ("   11 context", DiffKind::Context, "  11", "context"),
            ("+\t12\tcode", DiffKind::Added, "\t12", "code"),
            ("+\u{feff}9\u{a0}code", DiffKind::Added, "\u{feff}9", "code"),
            ("+9 code", DiffKind::Added, "9", "code"),
            ("+   code", DiffKind::Added, "  ", "code"),
            ("+   ", DiffKind::Added, "  ", ""),
            ("+ code", DiffKind::Added, "", "code"),
            ("+ 9", DiffKind::Added, "", "9"),
        ] {
            let parsed = parse_renderable_diff_line(line);
            assert_eq!(
                (
                    parsed.kind,
                    parsed.line_number.as_str(),
                    parsed.content.as_str()
                ),
                (kind, number, content),
                "{line:?}"
            );
        }
    }

    /// senpi#8802: highlighted lines are cached per language, content and theme, and the
    /// rendered text is unchanged: another theme instance never reads the old colors.
    #[test]
    fn cached_highlighted_lines_match_a_fresh_render_under_each_theme() {
        use super::render_tool_diff;
        use crate::theme::{ColorMode, Theme};
        let diff = "-1 old\n+2 new\n 3 context\tline";
        let dark = Theme::builtin("dark", ColorMode::Color256).expect("dark theme");
        let light = Theme::builtin("light", ColorMode::Color256).expect("light theme");
        let first_dark = render_tool_diff(diff, Some("src/a.rs"), &dark);
        let again_dark = render_tool_diff(diff, Some("src/a.rs"), &dark);
        assert_eq!(first_dark, again_dark);
        let light_render = render_tool_diff(diff, Some("src/a.rs"), &light);
        assert_ne!(
            light_render, first_dark,
            "another theme instance drops the cached colors instead of reusing the old ones"
        );
        let dark_again = render_tool_diff(diff, Some("src/a.rs"), &dark);
        assert_eq!(
            dark_again, first_dark,
            "switching back renders the same styled lines again"
        );
        // The same diff with no file path is tab-expanded and never highlighted.
        let plain = render_tool_diff(diff, None, &dark);
        assert!(plain.contains("context   line"), "{plain:?}");
    }

    #[test]
    fn keeps_nonmatching_diff_lines_as_metadata() {
        for line in [
            "",
            "@@ -1 +1 @@",
            "+++ file",
            "+9code",
            "+\u{85}9 code",
            "+9 code\rmore",
        ] {
            let parsed = parse_renderable_diff_line(line);
            assert_eq!(parsed.kind, DiffKind::Meta, "{line:?}");
            assert_eq!(parsed.text, line);
        }
    }
}
