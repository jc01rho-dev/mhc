//! Port of senpi `packages/tui/src/scroll-region.ts`.
//!
//! Lets the terminal move the rows a fullscreen scroll keeps instead of writing them again:
//! `lines` rows up, or down when negative. The caller writes every row of `next` that still
//! differs from the returned screen.

/// Full-width rows of the screen that scroll together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollRows {
    pub top: usize,
    pub height: usize,
}

pub struct RegionScroll {
    /// Moves the rows inside the terminal; the rows it uncovers are blank.
    pub sequence: String,
    /// What the terminal shows after `sequence`, one entry per screen row; an uncovered row is "".
    pub screen: Vec<String>,
}

/// Lets the terminal move rows it already shows instead of writing them again: `lines` rows up,
/// or down when negative. `None` when that would not leave more rows of `next` in place than are
/// there already, as when the content changed along with its position. The caller writes every
/// row of `next` that still differs from the returned screen.
pub fn scroll_region(
    previous: &[String],
    next: &[String],
    rows: ScrollRows,
    lines: isize,
) -> Option<RegionScroll> {
    let distance = lines.unsigned_abs();
    if distance == 0 || distance >= rows.height {
        return None;
    }
    let bottom = rows.top.checked_add(rows.height)?;
    let mut screen = previous.to_vec();
    if screen.len() < bottom {
        screen.resize(bottom, String::new());
    }
    let mut gained: isize = 0;
    for offset in 0..rows.height {
        let row = rows.top + offset;
        let from = offset as isize + lines;
        let moved = if from >= 0 && (from as usize) < rows.height {
            previous
                .get(rows.top + from as usize)
                .cloned()
                .unwrap_or_default()
        } else {
            String::new()
        };
        screen[row] = moved.clone();
        let next_row = next.get(row).map(String::as_str).unwrap_or("");
        let previous_row = previous.get(row).map(String::as_str).unwrap_or("");
        if moved == next_row {
            gained += 1;
        }
        if previous_row == next_row {
            gained -= 1;
        }
    }
    if gained <= 0 {
        return None;
    }
    // The reset keeps uncovered rows blank on terminals that fill them with the current background color.
    let sequence = format!(
        "\x1b[0m\x1b[{};{}r\x1b[{distance}{}\x1b[r",
        rows.top + 1,
        bottom,
        if lines > 0 { "S" } else { "T" }
    );
    Some(RegionScroll { sequence, screen })
}

#[cfg(test)]
mod tests {
    use super::{ScrollRows, scroll_region};

    fn lines(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn moves_the_rows_up_and_blanks_the_uncovered_bottom() {
        let previous = lines(&["a", "b", "c", "d"]);
        let next = lines(&["b", "c", "d", "e"]);
        let scroll = scroll_region(&previous, &next, ScrollRows { top: 0, height: 4 }, 1)
            .expect("a scroll moves more rows than a repaint");
        assert_eq!(scroll.sequence, "\x1b[0m\x1b[1;4r\x1b[1S\x1b[r");
        assert_eq!(scroll.screen, lines(&["b", "c", "d", ""]));
    }

    #[test]
    fn moves_the_rows_down_inside_the_scroll_rows_only() {
        let previous = lines(&["dock", "b", "c", "d"]);
        let next = lines(&["dock", "", "b", "c"]);
        let scroll = scroll_region(&previous, &next, ScrollRows { top: 1, height: 3 }, -1)
            .expect("a scroll moves more rows than a repaint");
        assert_eq!(scroll.sequence, "\x1b[0m\x1b[2;4r\x1b[1T\x1b[r");
        assert_eq!(scroll.screen, lines(&["dock", "", "b", "c"]));
    }

    #[test]
    fn refuses_when_the_content_changed_along_with_its_position() {
        let previous = lines(&["a", "b", "c", "d"]);
        let next = lines(&["x", "y", "z", "w"]);
        assert!(scroll_region(&previous, &next, ScrollRows { top: 0, height: 4 }, 1).is_none());
    }

    #[test]
    fn refuses_a_move_that_covers_or_leaves_the_region() {
        let previous = lines(&["a", "b", "c", "d"]);
        let next = lines(&["b", "c", "d", "e"]);
        let rows = ScrollRows { top: 0, height: 4 };
        assert!(scroll_region(&previous, &next, rows, 0).is_none());
        assert!(scroll_region(&previous, &next, rows, 4).is_none());
        assert!(scroll_region(&previous, &next, rows, -4).is_none());
    }

    #[test]
    fn refuses_a_region_whose_bottom_overflows() {
        let previous = lines(&["a", "b"]);
        let next = lines(&["b", ""]);
        assert!(
            scroll_region(
                &previous,
                &next,
                ScrollRows {
                    top: usize::MAX,
                    height: 2
                },
                1
            )
            .is_none()
        );
    }
}
