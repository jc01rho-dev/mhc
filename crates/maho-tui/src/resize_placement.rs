//! Port of senpi `packages/tui/src/resize-placement.ts` (senpi c60d57f6c, PR #9897):
//! where the next frame continues after a multiplexer resized the pane.

use crate::utils::{grapheme_width, graphemes, strip_terminal_sequences, visible_width};

/// A screen cell as the terminal reports it, counted from one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenPosition {
    pub row: usize,
    pub column: usize,
}

/// The last frame as it was written, before the resize.
#[derive(Debug, Clone, Default)]
pub struct PaintedFrame {
    pub rows: Vec<String>,
    pub cursor_row: usize,
    pub cursor_column: usize,
    /// Rows before this one belong to the terminal's history and are not painted again.
    pub floor: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResizePlacement {
    /// The first row of the new frame to paint, and the screen row (from zero) it goes to.
    pub next: usize,
    pub screen_row: usize,
    /// How many rows of the last frame are left to the terminal: every one before this index.
    pub left: usize,
}

/// How many screen rows a written row takes once the terminal has wrapped it at `columns`: all of
/// it, or up to and with the character at `cell`. A wide character that does not fit goes to the
/// next row whole.
fn wrapped_height(row: &str, columns: usize, cell: Option<usize>) -> usize {
    let width = visible_width(row);
    if width <= columns {
        return 1;
    }
    let text = strip_terminal_sequences(row);
    if text.encode_utf16().count() == width {
        let cell = cell.map_or(width, |cell| (cell + 1).min(width));
        return cell.div_ceil(columns).max(1);
    }
    let mut height = 1;
    let mut used = 0;
    let mut passed = 0;
    for segment in graphemes(&text) {
        if cell.is_some_and(|cell| passed > cell) {
            break;
        }
        let cells = grapheme_width(segment);
        if used + cells > columns {
            height += 1;
            used = 0;
        }
        used += cells;
        passed += cells;
    }
    height
}

/// What stays the same in a row when it is laid out for another width: no spaces, no borders or rules.
pub fn row_content(row: &str) -> String {
    strip_terminal_sequences(row)
        .chars()
        .filter(|ch| !ch.is_whitespace() && !('\u{2500}'..='\u{259f}').contains(ch))
        .collect()
}

/// Enough text to tell a place in the transcript, short enough to end before a part that differs.
pub const ANCHOR_CHARS: usize = 48;
pub const ANCHOR_SEARCH_ROWS: usize = 4_000;

/// The first `chars` characters of `text`, for anchors that stay on character boundaries.
pub(crate) fn prefix_chars(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

pub fn occurrences(text: &str, part: &str) -> Vec<usize> {
    let mut found = Vec::new();
    if part.is_empty() {
        return found;
    }
    let mut from = 0;
    while let Some(at) = text[from..].find(part) {
        let index = from + at;
        found.push(index);
        from = index + 1;
        if from > text.len() {
            break;
        }
        // Keep scanning on a character boundary.
        while from < text.len() && !text.is_char_boundary(from) {
            from += 1;
        }
    }
    found
}

/// A cursor past the row's text, or in the last cell with a wrap pending, is clamped rather than wrapped.
fn wraps_before_cursor(frame: &PaintedFrame, columns: usize) -> usize {
    let row = frame.rows.get(frame.cursor_row).map_or("", String::as_str);
    wrapped_height(row, columns, Some(frame.cursor_column)).saturating_sub(1)
}

/// Finds where the next frame continues after a resize (oh-my-openagent#18077, senpi#9137).
///
/// Terminals differ in what a resize does to the rows: one pulls rows back out of its history when
/// it grows, another keeps them there and adds empty rows below, and all of them wrap the rows
/// themselves. The reported cursor tells which rows of the last frame are still on the screen.
/// Everything above the returned place is on the screen or in the history already and stays
/// untouched, so nothing is repeated and nothing is lost.
pub fn place_after_resize(
    frame: &PaintedFrame,
    reported: ScreenPosition,
    columns: usize,
    height: usize,
    next: &[String],
) -> Option<ResizePlacement> {
    let height_of = |row: usize| -> isize {
        let row = frame.rows.get(row).map_or("", String::as_str);
        wrapped_height(row, columns, None) as isize
    };
    // A frame shorter than the screen can leave the cursor on an empty row below its text.
    let above = reported.row as isize - 1 - wraps_before_cursor(frame, columns) as isize;

    let mut left = frame.cursor_row;
    let mut counted: isize = 0;
    while left > frame.floor && counted < above {
        left -= 1;
        counted += height_of(left);
    }
    let mut screen_row = above - counted;
    if screen_row < 0 {
        // The top row is cut: its beginning is in the history, so its rest stays where it is.
        screen_row += height_of(left);
        left += 1;
    }

    let search_from = next.len().saturating_sub(ANCHOR_SEARCH_ROWS);
    let mut next_starts = std::collections::HashMap::new();
    let mut next_ends = std::collections::HashMap::new();
    let mut next_text = String::new();
    for (index, line) in next.iter().enumerate().skip(search_from) {
        let text = row_content(line);
        if text.is_empty() {
            continue;
        }
        next_starts.insert(next_text.len(), index);
        next_text.push_str(&text);
        next_ends.insert(next_text.len(), index + 1);
    }
    let contents: Vec<String> = frame
        .rows
        .get(left.min(frame.rows.len())..)
        .unwrap_or(&[])
        .iter()
        .map(|row| row_content(row))
        .collect();
    let joined = contents.join("");
    let mut rest = joined.as_str();
    for (i, content) in contents.iter().enumerate() {
        let content_len = content.len();
        if !content.is_empty() {
            // The longer text tells repeated rows apart, but near the end it can run into rows
            // that show the width itself.
            for anchor in [prefix_chars(rest, ANCHOR_CHARS), content.clone()] {
                // The tail is short, so a repeated text is told apart by how often it still follows.
                let following = occurrences(rest, &anchor).len();
                let places = occurrences(&next_text, &anchor);
                let at = if following == 0 {
                    None
                } else {
                    places
                        .len()
                        .checked_sub(following)
                        .and_then(|i| places.get(i))
                        .copied()
                };
                let Some(mut target) = at.and_then(|at| next_starts.get(&at).copied()) else {
                    continue;
                };
                let mut own = left + i;
                // Borders and empty rows above the anchor go with it.
                while own > left
                    && target > 0
                    && contents[own - left - 1].is_empty()
                    && row_content(&next[target - 1]).is_empty()
                {
                    own -= 1;
                    target -= 1;
                }
                for row in left..own {
                    screen_row += height_of(row);
                }
                return (screen_row >= 0 && (screen_row as usize) < height).then_some(
                    ResizePlacement {
                        next: target,
                        screen_row: screen_row as usize,
                        left: own,
                    },
                );
            }
        }
        rest = &rest[content_len.min(rest.len())..];
    }
    // Nothing left on the screen can be recognised: go on after the last row that was left to the terminal.
    let last_kept = left.min(frame.rows.len());
    for kept in (0..last_kept).rev() {
        let text = row_content(&frame.rows[kept]);
        if text.is_empty() {
            continue;
        }
        let mut combined = text.clone();
        combined.push_str(&joined);
        let following = occurrences(&combined, &text).len();
        let places = occurrences(&next_text, &text);
        let at = if following == 0 {
            None
        } else {
            places
                .len()
                .checked_sub(following)
                .and_then(|i| places.get(i))
                .copied()
        };
        let Some(at) = at else {
            return None;
        };
        let Some(mut target) = next_ends.get(&(at + text.len())).copied() else {
            return None;
        };
        let mut empty = kept + 1;
        while empty < left
            && next
                .get(target)
                .is_some_and(|line| row_content(line).is_empty())
        {
            target += 1;
            empty += 1;
        }
        return (target < next.len() && screen_row >= 0 && (screen_row as usize) < height)
            .then_some(ResizePlacement {
                next: target,
                screen_row: screen_row as usize,
                left,
            });
    }
    None
}

/// Whether spaces written after `text` are visible: on a background, inverted, underlined, struck
/// through or linked.
fn paints_spaces(text: &str) -> bool {
    if let Some(link) = text.rfind("\x1b]8;") {
        let tail = &text[link + 4..];
        let closed = tail
            .split_once(';')
            .is_some_and(|(_, rest)| rest.starts_with('\x07') || rest.starts_with("\x1b\\"));
        if !closed {
            return true;
        }
    }
    let mut on = std::collections::HashSet::new();
    let bytes = text.as_bytes();
    let mut at = 0;
    while at + 2 <= bytes.len() {
        if bytes[at] != 0x1b || bytes[at + 1] != b'[' {
            at += 1;
            continue;
        }
        let mut end = at + 2;
        while end < bytes.len()
            && (bytes[end].is_ascii_digit() || bytes[end] == b';' || bytes[end] == b':')
        {
            end += 1;
        }
        if end < bytes.len() && bytes[end] == b'm' {
            let parameters = &text[at + 2..end];
            let codes: Vec<&str> = parameters.split(';').collect();
            let mut index = 0;
            while index < codes.len() {
                let raw = codes[index];
                // JavaScript's `parseInt`: the leading decimal digits, ignoring a `:subparams` suffix.
                let code: i32 = if raw.is_empty() {
                    0
                } else {
                    raw.split(':')
                        .next()
                        .and_then(|head| head.parse().ok())
                        .unwrap_or(-1)
                };
                match code {
                    0 => on.clear(),
                    4 => {
                        if raw == "4:0" {
                            on.remove("underline");
                        } else {
                            on.insert("underline");
                        }
                    }
                    21 => {
                        on.insert("underline");
                    }
                    24 => {
                        on.remove("underline");
                    }
                    7 => {
                        on.insert("inverse");
                    }
                    27 => {
                        on.remove("inverse");
                    }
                    9 => {
                        on.insert("strike");
                    }
                    29 => {
                        on.remove("strike");
                    }
                    53 => {
                        on.insert("overline");
                    }
                    55 => {
                        on.remove("overline");
                    }
                    40..=48 | 100..=107 => {
                        on.insert("background");
                    }
                    49 => {
                        on.remove("background");
                    }
                    _ => {}
                }
                // The parts of an extended colour are not codes of their own.
                if matches!(code, 38 | 48 | 58) && !raw.contains(':') {
                    index += match codes.get(index + 1).copied() {
                        Some("5") => 2,
                        Some("2") => 4,
                        _ => 0,
                    };
                }
                index += 1;
            }
            at = end + 1;
            continue;
        }
        at += 1;
    }
    !on.is_empty()
}

/// Drops spaces at the end of a row that nobody can see. A terminal that gets narrower wraps them
/// into an empty row of their own; the row is cleared before it is written, so they do nothing else.
pub fn without_trailing_blanks(row: &str) -> String {
    let bytes = row.as_bytes();
    let mut end = row.len();
    let mut sequences = String::new();
    let mut trimmed = false;
    while end > 0 {
        let last = bytes[end - 1];
        if last == b' ' {
            let mut start = end - 1;
            while start > 0 && bytes[start - 1] == b' ' {
                start -= 1;
            }
            if paints_spaces(&row[..start]) {
                break;
            }
            end = start;
            trimmed = true;
            continue;
        }
        if last != b'm' {
            break;
        }
        let Some(start) = row[..end - 1].rfind("\x1b[") else {
            break;
        };
        let sequence = &row[start..end];
        let body = &sequence[2..sequence.len() - 1];
        if !sequence.ends_with('m')
            || !body
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b';' || byte == b':')
        {
            break;
        }
        sequences = format!("{sequence}{sequences}");
        end = start;
    }
    if trimmed {
        format!("{}{}", &row[..end], sequences)
    } else {
        row.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn trailing_blanks_go_when_nobody_can_see_them() {
        assert_eq!(without_trailing_blanks("text   "), "text");
        assert_eq!(without_trailing_blanks("     "), "");
        assert_eq!(
            without_trailing_blanks("\x1b[31mred\x1b[39m   \x1b[0m"),
            "\x1b[31mred\x1b[39m\x1b[0m"
        );
        assert_eq!(
            without_trailing_blanks("\x1b[38;5;44mcolour  \x1b[0m"),
            "\x1b[38;5;44mcolour\x1b[0m"
        );
        assert_eq!(
            without_trailing_blanks("\x1b[41mbox\x1b[49m  "),
            "\x1b[41mbox\x1b[49m"
        );
    }

    #[test]
    fn trailing_blanks_stay_where_they_paint_something() {
        for row in [
            "\x1b[48;2;1;2;3m  \x1b[0m",
            "\x1b[41mbox  \x1b[49m",
            "\x1b[7m \x1b[27m",
            "\x1b[4mlink  \x1b[24m",
            "\x1b[9mgone  \x1b[29m",
            "\x1b]8;;https://example.com\x07link  ",
            "plain",
        ] {
            assert_eq!(without_trailing_blanks(row), row);
        }
    }

    #[test]
    fn finds_the_first_row_of_a_cursor_in_a_row_that_wraps() {
        let cases: [(&str, Vec<&str>, &str, usize, usize, ScreenPosition); 2] = [
            (
                "with the wrap still pending",
                vec!["L00", "L01", "L02"],
                "0123456789",
                10,
                5,
                ScreenPosition { row: 5, column: 5 },
            ),
            (
                "on a wide character that wraps early",
                vec!["L00", "L01"],
                "aaaa한글",
                4,
                5,
                ScreenPosition { row: 4, column: 1 },
            ),
        ];
        for (name, above, last, cursor_column, columns, reported) in cases {
            let mut rows = strings(&above);
            rows.push(last.to_string());
            let frame = PaintedFrame {
                rows: rows.clone(),
                cursor_row: above.len(),
                cursor_column,
                floor: 0,
            };
            assert_eq!(
                place_after_resize(&frame, reported, columns, 10, &rows),
                Some(ResizePlacement {
                    next: 0,
                    screen_row: 0,
                    left: 0,
                }),
                "{name}"
            );
        }
    }
}
