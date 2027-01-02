//! Port of senpi `packages/tui/src/components/text.ts`.

use crate::components::box_::BackgroundFn;
use crate::tui::Component;
use crate::utils::{apply_background_to_line, visible_width, wrap_text_with_ansi};

pub struct Text {
    text: String,
    padding_x: usize,
    padding_y: usize,
    custom_bg_fn: Option<BackgroundFn>,
    cached_text: Option<String>,
    cached_width: Option<usize>,
    cached_lines: Option<Vec<String>>,
    wrap_state: Option<WrapState>,
}

/// The last wrap, so a text that grew only on its last line rewraps just that line.
struct WrapState {
    text: String,
    width: usize,
    wrapped: Vec<String>,
    padded: Vec<String>,
    /// Where the last source line starts; 0 when there is one line or the prefix holds ANSI codes.
    last_line_start: usize,
    /// Wrapped rows the source lines before the last one produced.
    rows_before: usize,
}

impl Text {
    pub fn new(text: impl Into<String>) -> Self {
        Self::with_padding(text, 1, 1)
    }

    pub fn with_padding(text: impl Into<String>, padding_x: usize, padding_y: usize) -> Self {
        Self {
            text: text.into(),
            padding_x,
            padding_y,
            custom_bg_fn: None,
            cached_text: None,
            cached_width: None,
            cached_lines: None,
            wrap_state: None,
        }
    }

    pub fn set_text(&mut self, text: impl Into<String>) {
        let text = text.into();
        if text == self.text {
            return;
        }
        self.text = text;
        self.cached_text = None;
        self.cached_width = None;
        self.cached_lines = None;
    }

    pub fn set_custom_bg_fn(&mut self, custom_bg_fn: Option<BackgroundFn>) {
        self.custom_bg_fn = custom_bg_fn;
        self.cached_text = None;
        self.cached_width = None;
        self.cached_lines = None;
        self.wrap_state = None;
    }
}

impl Component for Text {
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }

    fn invalidate(&mut self) {
        self.cached_text = None;
        self.cached_width = None;
        self.cached_lines = None;
        self.wrap_state = None;
    }

    fn render(&mut self, width: usize) -> Vec<String> {
        if let (Some(lines), Some(cached_text), Some(cached_width)) =
            (&self.cached_lines, &self.cached_text, self.cached_width)
            && cached_text == &self.text
            && cached_width == width
        {
            return lines.clone();
        }

        if self.text.trim().is_empty() {
            self.cached_text = Some(self.text.clone());
            self.cached_width = Some(width);
            self.cached_lines = Some(Vec::new());
            self.wrap_state = None;
            return Vec::new();
        }

        let padding_x = self.padding_x.min(width.saturating_sub(1) / 2);
        let content_width = (width.saturating_sub(padding_x * 2)).max(1);

        // PERF-DIVERGENCE(senpi text.ts): upstream reuses the unchanged lines before the last one
        // through `splitLinesWithAnsi` and its last-line wrap state; this port reuses the rows
        // before the last source line when the prefix holds no ANSI codes and wraps the rest.
        let reused = self.wrap_state.as_ref().and_then(|previous| {
            if previous.width != width || previous.last_line_start == 0 {
                return None;
            }
            let start = previous.last_line_start;
            if self.text.len() < start
                || self.text.as_bytes()[..start] != previous.text.as_bytes()[..start]
                || previous.text[..start].contains('\x1b')
            {
                return None;
            }
            Some((
                previous.wrapped[..previous.rows_before].to_vec(),
                previous.padded[..previous.rows_before].to_vec(),
                self.text[start..].replace('\t', "   "),
            ))
        });
        let (wrapped_lines, mut content_lines) = match reused {
            Some((mut prefix, padded, rest)) => {
                prefix.extend(wrap_text_with_ansi(&rest, content_width));
                (prefix, padded)
            }
            None => (
                wrap_text_with_ansi(&self.text.replace('\t', "   "), content_width),
                Vec::new(),
            ),
        };

        let left_margin = " ".repeat(padding_x);
        let right_margin = " ".repeat(padding_x);
        for line in wrapped_lines.iter().skip(content_lines.len()) {
            let line_with_margins = format!("{left_margin}{line}{right_margin}");
            let rendered = match &self.custom_bg_fn {
                Some(bg_fn) => apply_background_to_line(&line_with_margins, width, bg_fn.as_ref()),
                None => {
                    let visible_len = visible_width(&line_with_margins);
                    let padding_needed = width.saturating_sub(visible_len);
                    format!("{line_with_margins}{}", " ".repeat(padding_needed))
                }
            };
            content_lines.push(rendered);
        }

        let empty_line = " ".repeat(width);
        let mut empty_lines = Vec::with_capacity(self.padding_y);
        for _ in 0..self.padding_y {
            let line = match &self.custom_bg_fn {
                Some(bg_fn) => apply_background_to_line(&empty_line, width, bg_fn.as_ref()),
                None => empty_line.clone(),
            };
            empty_lines.push(line);
        }

        let mut result = Vec::with_capacity(empty_lines.len() * 2 + content_lines.len());
        result.extend(empty_lines.iter().cloned());
        result.extend(content_lines.iter().cloned());
        result.extend(empty_lines);

        self.cached_text = Some(self.text.clone());
        self.cached_width = Some(width);
        self.cached_lines = Some(result.clone());
        let last_line_start = self.text.rfind('\n').map_or(0, |index| index + 1);
        self.wrap_state = (last_line_start > 0 && !self.text[..last_line_start].contains('\x1b'))
            .then(|| {
                let tail = self.text[last_line_start..].replace('\t', "   ");
                let tail_rows = wrap_text_with_ansi(&tail, content_width).len();
                WrapState {
                    text: self.text.clone(),
                    width,
                    wrapped: wrapped_lines.clone(),
                    padded: content_lines,
                    last_line_start,
                    rows_before: wrapped_lines.len().saturating_sub(tail_rows),
                }
            });

        if result.is_empty() {
            vec![String::new()]
        } else {
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growing_text_reuses_unchanged_padded_rows() {
        use std::{cell::Cell, rc::Rc};

        let calls = Rc::new(Cell::new(0));
        let count = Rc::clone(&calls);
        let background: BackgroundFn = Rc::new(move |line| {
            count.set(count.get() + 1);
            line.to_owned()
        });
        let mut text = Text::with_padding("first\nsecond\nthird", 0, 0);
        text.set_custom_bg_fn(Some(Rc::clone(&background)));
        text.render(40);
        calls.set(0);
        text.set_text("first\nsecond\nthird updated");
        let reused = text.render(40);
        let reused_calls = calls.get();

        calls.set(0);
        let mut fresh = Text::with_padding("first\nsecond\nthird updated", 0, 0);
        fresh.set_custom_bg_fn(Some(background));
        assert_eq!(reused, fresh.render(40));
        assert!(reused_calls < calls.get());
    }

    #[test]
    fn growing_text_across_line_breaks_matches_a_fresh_render() {
        let mut text = Text::with_padding("first\nsecond", 0, 0);
        text.render(5);
        for source in [
            "first\nsecond more",
            "first\nsecond more\r\nthird",
            "first\nsecond more\r\nthird\n",
        ] {
            text.set_text(source);
            let actual = text.render(5);
            let expected = Text::with_padding(source, 0, 0).render(5);
            assert_eq!(actual, expected, "{source:?}");
        }
    }

    #[test]
    fn growing_text_after_crlf_matches_a_fresh_render() {
        let mut text = Text::with_padding("first\r\nsecond", 0, 0);
        text.render(40);
        text.set_text("first\r\nsecond updated");
        let actual = text.render(40);
        let expected = Text::with_padding("first\r\nsecond updated", 0, 0).render(40);
        assert_eq!(actual, expected);
    }
}
