//! Port of senpi `packages/tui/src/pane-text.ts` (senpi c60d57f6c, PR #9897): what a
//! multiplexer says is in the pane, and where the next frame continues from it.

use crate::process_env;
use crate::resize_placement::{
    ANCHOR_CHARS, ANCHOR_SEARCH_ROWS, ResizePlacement, occurrences, prefix_chars, row_content,
};
use crate::tmux_cursor_query::{TmuxExecFile, exec_file_sync};

/// What a multiplexer says is in the pane: the end of its history, then the `height` rows of the screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneText {
    pub columns: usize,
    pub height: usize,
    pub rows: Vec<String>,
}

/// Where the screen of a painted frame began, in the text of the frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameMark {
    pub at: u64,
    /// Text from there on, and the first row alone: a short frame can end in rows that show the
    /// width itself.
    pub anchors: Vec<String>,
    /// Characters from there to the end of the frame.
    pub length: usize,
}

const HISTORY_ROWS: usize = 2_000;
const READ_TIMEOUT_MS: u64 = 250;
/// tmux resizes a pane at once, but tells its program up to 250 ms later. Frames written in
/// between can be damaged.
const SETTLED_MS: u64 = 500;

/// The tmux pane this process runs in, when `TMUX_PANE` names one; nothing is asked outside tmux.
pub fn tmux_pane_reader() -> Option<String> {
    let pane = process_env::var("TMUX_PANE")?;
    let rest = pane.strip_prefix('%')?;
    (!rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit())).then_some(pane)
}

/// Reads the pane of tmux: its size, the end of its history, and the `height` rows of the screen.
pub fn read_tmux_pane(pane: &str, exec_file: Option<&TmuxExecFile>) -> Option<PaneText> {
    let args: Vec<String> = vec![
        "display-message".to_string(),
        "-p".to_string(),
        "-t".to_string(),
        pane.to_string(),
        "#{pane_width} #{pane_height}".to_string(),
        ";".to_string(),
        "capture-pane".to_string(),
        "-p".to_string(),
        "-S".to_string(),
        format!("-{HISTORY_ROWS}"),
        "-t".to_string(),
        pane.to_string(),
    ];
    let output = match exec_file {
        Some(exec_file) => exec_file("tmux", &args),
        None => exec_file_sync("tmux", &args, READ_TIMEOUT_MS),
    }
    .ok()?;
    // senpi's `output.slice(0, -1).split("\n")`: the capture ends with a newline.
    let trimmed = output.strip_suffix('\n').unwrap_or(&output);
    let mut lines = trimmed.split('\n');
    let header = lines.next().unwrap_or("");
    let mut parts = header.split(' ');
    let columns = parts.next()?.parse::<usize>().ok()?;
    let height = parts.next()?.parse::<usize>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let rows: Vec<String> = lines.map(str::to_string).collect();
    if rows.len() < height {
        return None;
    }
    Some(PaneText {
        columns,
        height,
        rows,
    })
}

/// Adds the mark of the frame just painted and drops those that are not needed: one settled mark is enough.
pub fn mark_frame(marks: Vec<FrameMark>, rows: &[String], top: usize, now: u64) -> Vec<FrameMark> {
    let contents: Vec<String> = rows
        .get(top.min(rows.len())..)
        .unwrap_or(&[])
        .iter()
        .map(|row| row_content(row))
        .filter(|part| !part.is_empty())
        .collect();
    let text = contents.join("");
    let settled = marks
        .iter()
        .rposition(|mark| now.saturating_sub(mark.at) >= SETTLED_MS);
    let mut kept = settled.map_or_else(|| marks.clone(), |index| marks[index..].to_vec());
    if text.is_empty() {
        return kept;
    }
    let anchors = vec![
        prefix_chars(&text, ANCHOR_CHARS),
        prefix_chars(contents.first().map_or("", String::as_str), ANCHOR_CHARS),
    ];
    kept.push(FrameMark {
        at: now,
        anchors,
        length: text.len(),
    });
    kept
}

struct RowText {
    text: String,
    /// Where each row with text starts, and the row.
    starts: Vec<(usize, usize)>,
}

fn row_text(rows: &[String], from: usize) -> RowText {
    let mut starts = Vec::new();
    let mut text = String::new();
    for (row, line) in rows.iter().enumerate().skip(from) {
        let part = row_content(line);
        if part.is_empty() {
            continue;
        }
        starts.push((text.len(), row));
        text.push_str(&part);
    }
    RowText { text, starts }
}

/// Finds where the next frame continues from the text that is really in the pane
/// (oh-my-openagent#18077): after the last row that is there without a gap since the marked
/// frame, or from the top of the screen.
pub fn place_after_pane_text(
    pane: &PaneText,
    mark: &FrameMark,
    next: &[String],
) -> Option<ResizePlacement> {
    let frame = row_text(next, next.len().saturating_sub(ANCHOR_SEARCH_ROWS));
    let shown = row_text(&pane.rows, 0);
    let mut from: Option<usize> = None;
    let mut best: Option<(usize, usize)> = None;
    for anchor in &mark.anchors {
        let places = occurrences(&frame.text, anchor);
        // Text is added at the end, so among equal places the marked one still has at least as
        // much text behind it.
        let limit = frame.text.len().saturating_sub(mark.length);
        from = places
            .iter()
            .rev()
            .find(|place| **place <= limit)
            .copied()
            .or_else(|| places.first().copied());
        let Some(from) = from else {
            continue;
        };
        for at in occurrences(&shown.text, anchor) {
            let mut length = anchor.len();
            let shown_tail = &shown.text[at + length..];
            let frame_tail = &frame.text[from + length..];
            for (shown_char, frame_char) in shown_tail.chars().zip(frame_tail.chars()) {
                if shown_char != frame_char {
                    break;
                }
                length += shown_char.len_utf8();
            }
            if best.is_none_or(|(_, best_length)| length >= best_length) {
                best = Some((at, length));
            }
        }
        if best.is_some() {
            break;
        }
    }
    let from = from?;
    let screen_top = pane.rows.len() as isize - pane.height as isize;
    let place = |row: usize, pane_row: isize| -> ResizePlacement {
        let screen_row = (pane_row - screen_top).max(0) as usize;
        ResizePlacement {
            next: row,
            screen_row: screen_row.min(pane.height.saturating_sub(1)),
            left: 0,
        }
    };
    let Some((best_at, best_length)) = best else {
        // Nothing of it is there. What the screen shows moves up into the history, and the text follows.
        let row = frame
            .starts
            .iter()
            .rev()
            .find(|(offset, _)| *offset <= from)
            .map_or(0, |(_, row)| *row);
        let last_shown = pane
            .rows
            .iter()
            .rposition(|row| !row.trim().is_empty())
            .map_or(0, |row| row + 1);
        return Some(place(row, last_shown as isize));
    };

    // Both wrap the text in their own way: only where a row begins in both, painting can start.
    let pane_rows: std::collections::HashMap<usize, usize> = shown
        .starts
        .iter()
        .map(|(offset, row)| (*offset, *row))
        .collect();
    let end = from + best_length;
    let mut found: Option<ResizePlacement> = None;
    for (offset, row) in &frame.starts {
        if *offset < from {
            continue;
        }
        let mut pane_row = pane_rows.get(&(best_at + offset - from)).copied();
        if *offset >= end {
            let last = shown
                .starts
                .iter()
                .rev()
                .find(|(start, _)| *start < best_at + best_length);
            // The text goes on in the middle of a pane row: repeat from the last common beginning.
            let ends = last.is_some_and(|(start, last_row)| {
                row_content(&pane.rows[*last_row]).len() + *start == best_at + best_length
            });
            pane_row = ends.and_then(|ends| {
                ends.then(|| last.map(|(_, last_row)| *last_row + 1))
                    .flatten()
            });
        }
        if let Some(mut pane_row) = pane_row {
            let mut first = *row;
            // Borders and empty rows above go with it.
            while first > 0 && row_content(&next[first - 1]).is_empty() {
                if *offset < end {
                    if pane_row as isize <= screen_top
                        || pane_row == 0
                        || !row_content(&pane.rows[pane_row - 1]).is_empty()
                    {
                        break;
                    }
                    pane_row -= 1;
                }
                first -= 1;
            }
            found = Some(place(first, pane_row as isize));
            if pane_row as isize >= screen_top {
                return found;
            }
        }
        if *offset >= end {
            break;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resize_placement::ResizePlacement;
    use crate::tmux_cursor_query::TmuxExecFile;
    use std::sync::Arc;

    fn mark(rows: &[String], top: usize) -> FrameMark {
        mark_frame(Vec::new(), rows, top, 0)
            .into_iter()
            .next()
            .expect("a non-empty frame marks itself")
    }

    fn rows(from: usize, to: usize) -> Vec<String> {
        (from..to)
            .map(|index| format!("row {index} of the text"))
            .collect()
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn repaints_the_screen_from_its_first_row_when_the_missing_one_belongs_below_it() {
        let next = [rows(0, 40), strings(&["─────", "> "])].concat();
        let pane = PaneText {
            columns: 60,
            height: 10,
            rows: [rows(0, 25), strings(&["> ", "", "", "", ""])].concat(),
        };
        assert_eq!(
            place_after_pane_text(&pane, &mark(&rows(0, 20), 10), &next),
            Some(ResizePlacement {
                next: 20,
                screen_row: 0,
                left: 0,
            })
        );
    }

    #[test]
    fn starts_at_the_top_of_the_screen_when_the_missing_row_belongs_into_the_history() {
        let next = [rows(0, 40), strings(&["> "])].concat();
        let pane = PaneText {
            columns: 60,
            height: 5,
            rows: [rows(0, 15), rows(30, 40), strings(&["> "])].concat(),
        };
        assert_eq!(
            place_after_pane_text(&pane, &mark(&rows(0, 12), 5), &next),
            Some(ResizePlacement {
                next: 15,
                screen_row: 0,
                left: 0,
            })
        );
    }

    #[test]
    fn leaves_what_is_there_when_nothing_of_the_frame_is_found() {
        let pane = PaneText {
            columns: 60,
            height: 6,
            rows: strings(&["$ other", "text", "", "", "", ""]),
        };
        let next = [rows(0, 8), strings(&["> "])].concat();
        assert_eq!(
            place_after_pane_text(&pane, &mark(&rows(0, 8), 2), &next),
            Some(ResizePlacement {
                next: 2,
                screen_row: 2,
                left: 0,
            })
        );
    }

    #[test]
    fn starts_only_where_a_row_begins_in_the_pane_and_in_the_frame() {
        let words = "one two three four five six seven eight nine ten";
        let pane = PaneText {
            columns: 20,
            height: 5,
            rows: strings(&[
                "head",
                "one two three four",
                "five six seven eight",
                "nine ten",
                "> ",
            ]),
        };
        let next = strings(&[
            "head",
            "one two three four five six",
            "seven eight nine ten",
            "tail",
            "> ",
        ]);
        assert_eq!(
            place_after_pane_text(&pane, &mark(&strings(&["head", words]), 1), &next),
            Some(ResizePlacement {
                next: 1,
                screen_row: 1,
                left: 0,
            })
        );
    }

    #[test]
    fn keeps_the_newest_frame_from_before_a_resize_could_have_damaged_one() {
        let mut marks: Vec<FrameMark> = Vec::new();
        for now in [0u64, 100, 450, 700, 900] {
            marks = mark_frame(marks, &rows(0, 5), 0, now);
        }
        assert_eq!(
            marks.iter().map(|mark| mark.at).collect::<Vec<_>>(),
            vec![100, 450, 700, 900]
        );
    }

    #[test]
    fn reads_the_pane_from_tmux() {
        let exec: TmuxExecFile = Arc::new(|file: &str, args: &[String]| {
            assert_eq!(file, "tmux");
            assert!(args.iter().any(|arg| arg == "%3"), "{args:?}");
            assert!(args.iter().any(|arg| arg == "-2000"), "{args:?}");
            Ok("60 2\nfirst\nsecond\n".to_string())
        });
        assert_eq!(
            read_tmux_pane("%3", Some(&exec)),
            Some(PaneText {
                columns: 60,
                height: 2,
                rows: strings(&["first", "second"]),
            })
        );
    }

    #[test]
    fn rejects_a_pane_shorter_than_its_height() {
        let exec: TmuxExecFile =
            Arc::new(|_file: &str, _args: &[String]| Ok("60 3\nonly\n".to_string()));
        assert_eq!(read_tmux_pane("%3", Some(&exec)), None);
    }
}
