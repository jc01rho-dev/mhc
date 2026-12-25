//! Port of senpi `packages/tui/src/tmux-reflow.ts`.

use crate::tmux_cursor_query::{TmuxExecFile, exec_file_sync};
use crate::utils::strip_terminal_sequences;

const PROBE_TIMEOUT_MS: u64 = 150;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxReflow {
    pub width: usize,
    pub height: usize,
    pub cursor_row: usize,
    pub rows: Vec<String>,
}

/// Join only tmux soft wraps, from the visible top through the real cursor. Never request history.
pub fn read_tmux_reflow(pane: &str, exec_file: Option<&TmuxExecFile>) -> Option<TmuxReflow> {
    let args: Vec<String> = vec![
        "display-message".to_string(),
        "-p".to_string(),
        "-t".to_string(),
        pane.to_string(),
        "#{pane_width} #{pane_height} #{cursor_y}".to_string(),
        ";".to_string(),
        "capture-pane".to_string(),
        "-p".to_string(),
        "-J".to_string(),
        "-t".to_string(),
        pane.to_string(),
        "-E".to_string(),
        "#{cursor_y}".to_string(),
    ];
    let output = match exec_file {
        Some(exec_file) => exec_file("tmux", &args),
        None => exec_file_sync("tmux", &args, PROBE_TIMEOUT_MS),
    }
    .ok()?;
    if !output.ends_with('\n') {
        return None;
    }
    let mut lines = output[..output.len() - 1].split('\n');
    let header = lines.next()?;
    let parts: Vec<&str> = header.split(' ').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    let width = parts[0].parse::<usize>().ok()?;
    let height = parts[1].parse::<usize>().ok()?;
    let cursor_row = parts[2].parse::<usize>().ok()?;
    let rows: Vec<String> = lines.map(str::to_string).collect();
    if cursor_row >= height || rows.is_empty() || rows.len() > cursor_row + 1 {
        return None;
    }
    Some(TmuxReflow {
        width,
        height,
        cursor_row,
        rows,
    })
}

fn text(row: &str) -> String {
    strip_terminal_sequences(row).trim_end().to_string()
}

/// The cursor identifies the old hard row. Walk back only through rows still on the pane.
pub fn live_start(
    snapshot: &TmuxReflow,
    previous: &[String],
    cursor: usize,
    floor: usize,
    next: &[String],
) -> Option<usize> {
    // A hardware cursor can move above the floor without changing a row. The walk below then checks
    // no row at all, so the snapshot proves nothing about where the live rows start.
    if cursor < floor {
        return None;
    }
    let mut start = cursor + 1;
    let mut row = snapshot.rows.len() as i64 - 1;
    while row >= 0 && start > floor {
        let old = previous.get(start - 1)?;
        if text(old) != snapshot.rows[row as usize].trim_end() {
            return None;
        }
        start -= 1;
        row -= 1;
    }
    // Compare whole hard rows first. If a committed paragraph rewrapped, consume its text on
    // both sides until a shared row boundary, without constructing a second transcript.
    let mut target = 0;
    let mut index = 0;
    while index < start {
        if target >= next.len() {
            return None;
        }
        if previous.get(index) == next.get(target) {
            target += 1;
            index += 1;
            continue;
        }
        let mut old = text(previous.get(index)?);
        let mut current = text(next.get(target)?);
        target += 1;
        while old != current {
            if current.starts_with(&old) && index + 1 < start {
                current = current[old.len()..].trim_start().to_string();
                index += 1;
                old = text(previous.get(index)?).trim_start().to_string();
            } else if old.starts_with(&current) && target < next.len() {
                old = old[current.len()..].trim_start().to_string();
                current = text(next.get(target)?).trim_start().to_string();
                target += 1;
            } else {
                return None;
            }
        }
        index += 1;
    }
    Some(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(rows: &[&str]) -> TmuxReflow {
        TmuxReflow {
            width: 20,
            height: rows.len() + 1,
            cursor_row: rows.len().saturating_sub(1),
            rows: rows.iter().map(|row| (*row).to_string()).collect(),
        }
    }

    fn lines(rows: &[&str]) -> Vec<String> {
        rows.iter().map(|row| (*row).to_string()).collect()
    }

    #[test]
    fn walks_back_through_rows_still_on_the_pane_to_find_the_live_start() {
        let previous = lines(&["first", "second", "third", "fourth", "editor"]);
        let next = previous.clone();
        let snapshot = snapshot(&["fourth", "editor"]);
        assert_eq!(live_start(&snapshot, &previous, 4, 0, &next), Some(3));
    }

    #[test]
    fn rejects_a_cursor_that_no_longer_matches_the_previous_frame() {
        let previous = lines(&["first", "second", "third", "fourth", "editor"]);
        let changed = snapshot(&["other", "editor"]);
        assert_eq!(live_start(&changed, &previous, 4, 0, &previous), None);
        let missing = lines(&["first", "second"]);
        assert_eq!(
            live_start(&snapshot(&["second"]), &missing, 2, 0, &missing),
            None
        );
    }

    #[test]
    fn stops_walking_back_at_the_floor() {
        let previous = lines(&["first", "second", "editor"]);
        let snapshot = snapshot(&["second", "editor"]);
        assert_eq!(live_start(&snapshot, &previous, 2, 2, &previous), Some(2));
    }

    #[test]
    fn a_cursor_above_the_floor_is_not_accepted_without_checking_a_row() {
        let previous = lines(&["first", "second", "third", "editor"]);
        // Nothing on this pane matches the previous frame, yet no row would be compared.
        let unrelated = snapshot(&["other", "pane"]);
        assert_eq!(live_start(&unrelated, &previous, 0, 2, &previous), None);
        assert_eq!(live_start(&unrelated, &previous, 1, 2, &previous), None);
    }

    #[test]
    fn consumes_a_rewrapped_committed_paragraph_on_both_sides() {
        let previous = lines(&["first second", "third", "fourth", "editor"]);
        let next = lines(&["first", "second", "third", "fourth", "editor"]);
        let snapshot = snapshot(&["fourth", "editor"]);
        assert_eq!(live_start(&snapshot, &previous, 3, 0, &next), Some(3));
    }

    #[test]
    fn returns_none_when_a_committed_row_changed_in_an_unrelated_place() {
        let previous = lines(&["first", "second", "third", "fourth", "editor"]);
        let mut next = previous.clone();
        next[1] = "changed".to_string();
        let snapshot = snapshot(&["fourth", "editor"]);
        assert_eq!(live_start(&snapshot, &previous, 4, 0, &next), None);
    }
}
