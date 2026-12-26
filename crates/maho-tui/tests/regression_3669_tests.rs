//! Ports of senpi `packages/tui/test/regression-3669-held-relayout-rows.test.ts` (#3669,
//! rows 16/46): with the scrollback replay hold on, a held frame must never leave a row that
//! was on screen out of the buffer, nor re-emit unchanged scrollback rows.

use std::cell::RefCell;
use std::rc::Rc;

use maho_tui::components::text::Text;
use maho_tui::tui::{Component, Container, ScrollbackReplayHold, TuiBase};

use crate::common::CountingTerminal;

fn row_key(row: &str) -> String {
    row.trim_end()
        .split(' ')
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Minimal xterm.js-style buffer (screen plus scrollback), the Rust stand-in for upstream's
/// `terminal.getScrollBuffer()`: the vt100 `VirtualTerminal` in maho-test-support is built with
/// zero scrollback, and the raw byte stream counts in-place repaints as new rows. Only the
/// sequences the renderer emits are modeled: CR, LF, CUU/CUD/CHA/CUP, EL 2, ED 2, ED 3,
/// DECSTBM; SGR, private modes, OSC and APC are skipped.
pub struct ScrollBuffer {
    width: usize,
    height: usize,
    lines: Vec<Vec<char>>,
    ybase: usize,
    x: usize,
    y: usize,
    top: usize,
    bottom: usize,
}

impl ScrollBuffer {
    pub fn new(width: u16, height: u16) -> Self {
        let (width, height) = (width as usize, height as usize);
        Self {
            width,
            height,
            lines: vec![Vec::new(); height],
            ybase: 0,
            x: 0,
            y: 0,
            top: 0,
            bottom: height - 1,
        }
    }

    fn row_mut(&mut self) -> &mut Vec<char> {
        let index = self.ybase + self.y;
        &mut self.lines[index]
    }

    /// xterm.js `BufferService.scroll`: a region starting at the screen top pushes its top row
    /// into the scrollback; any other region shifts within itself.
    fn scroll(&mut self) {
        if self.top == 0 {
            let at = self.ybase + self.bottom + 1;
            self.lines.insert(at, Vec::new());
            self.ybase += 1;
        } else {
            self.lines.remove(self.ybase + self.top);
            self.lines.insert(self.ybase + self.bottom, Vec::new());
        }
    }

    fn line_feed(&mut self) {
        if self.y == self.bottom {
            self.scroll();
        } else if self.y + 1 < self.height {
            self.y += 1;
        }
    }

    fn put(&mut self, ch: char) {
        let x = self.x.min(self.width - 1);
        let row = self.row_mut();
        while row.len() <= x {
            row.push(' ');
        }
        row[x] = ch;
        self.x = (x + 1).min(self.width);
    }

    fn csi(&mut self, params: &str, final_byte: char) {
        if params.starts_with('?') {
            return;
        }
        let numbers: Vec<usize> = params
            .split(';')
            .map(|part| part.parse().unwrap_or(0))
            .collect();
        let first = numbers.first().copied().unwrap_or(0);
        match final_byte {
            'A' => self.y = self.y.saturating_sub(first.max(1)),
            'B' => self.y = (self.y + first.max(1)).min(self.height - 1),
            'G' => self.x = first.max(1) - 1,
            'H' => {
                self.y = (first.max(1) - 1).min(self.height - 1);
                self.x = numbers.get(1).copied().unwrap_or(1).max(1) - 1;
            }
            'K' if first == 2 => self.row_mut().clear(),
            'J' if first == 2 => {
                for y in 0..self.height {
                    let index = self.ybase + y;
                    self.lines[index].clear();
                }
            }
            'J' if first == 3 => {
                self.lines.drain(..self.ybase);
                self.ybase = 0;
            }
            'r' => {
                self.top = first.max(1) - 1;
                self.bottom = numbers
                    .get(1)
                    .copied()
                    .filter(|bottom| *bottom > 0)
                    .unwrap_or(self.height)
                    .min(self.height)
                    - 1;
                self.x = 0;
                self.y = 0;
            }
            _ => {}
        }
    }

    pub fn write(&mut self, data: &str) {
        let mut chars = data.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\r' => self.x = 0,
                '\n' => self.line_feed(),
                '\x1b' => match chars.next() {
                    Some('[') => {
                        let mut params = String::new();
                        for next in chars.by_ref() {
                            if ('\x40'..='\x7e').contains(&next) {
                                self.csi(&params, next);
                                break;
                            }
                            params.push(next);
                        }
                    }
                    Some(']' | '_' | 'P') => {
                        // OSC/APC/DCS: skip to BEL or ST.
                        while let Some(next) = chars.next() {
                            if next == '\x07' {
                                break;
                            }
                            if next == '\x1b' && chars.peek() == Some(&'\\') {
                                chars.next();
                                break;
                            }
                        }
                    }
                    _ => {}
                },
                ch if (ch as u32) < 0x20 => {}
                ch => self.put(ch),
            }
        }
    }

    /// Every row of scrollback and screen, trimmed, blank rows dropped (upstream `nonBlankRows`).
    fn non_blank_rows(&self) -> Vec<String> {
        self.lines
            .iter()
            .map(|row| row.iter().collect::<String>().trim_end().to_string())
            .filter(|row| !row.is_empty())
            .collect()
    }

    /// The visible screen rows (upstream `flushAndGetViewport`).
    pub fn viewport(&self) -> Vec<String> {
        self.lines[self.ybase..self.ybase + self.height]
            .iter()
            .map(|row| row.iter().collect::<String>().trim_end().to_string())
            .collect()
    }
}

/// Upstream `nonBlankRows(terminal)`: rows of the full buffer (scrollback included).
pub(crate) fn buffer_rows(terminal: &CountingTerminal) -> Vec<String> {
    let mut buffer = ScrollBuffer::new(terminal.columns, terminal.rows);
    buffer.write(&terminal.out);
    buffer.non_blank_rows()
}

pub fn screen_rows(terminal: &CountingTerminal) -> Vec<String> {
    let mut buffer = ScrollBuffer::new(terminal.columns, terminal.rows);
    buffer.write(&terminal.out);
    buffer.viewport()
}

fn text(content: &str) -> Rc<RefCell<Text>> {
    Rc::new(RefCell::new(Text::with_padding(content, 0, 0)))
}

fn count_exact(rows: &[String], needle: &str) -> usize {
    rows.iter().filter(|row| row.as_str() == needle).count()
}

/// senpi#3669 case 1/3: a streamed table that re-lays out above the viewport while growing
/// must keep every row that was on screen; no table row reaches the buffer twice either.
#[test]
fn keeps_old_top_row_when_table_relayouts_above_viewport() {
    let mut terminal = CountingTerminal::new(60, 12);
    let mut base = TuiBase::new();
    base.set_mux_detector(Box::new(|| false));
    let header = text("card header 0");
    let table = text("");
    base.add_child(header.clone());
    base.add_child(table.clone());
    base.add_child(text(
        &(0..7)
            .map(|index| format!("live row {index}"))
            .collect::<Vec<_>>()
            .join("\n"),
    ));
    let layout = |table: &Rc<RefCell<Text>>, rows: usize, wrapped: bool| {
        let mut lines: Vec<String> = (0..rows)
            .map(|index| {
                let mut line = format!("row {index} ");
                while line.chars().count() < 6 + rows {
                    line.push('w');
                }
                line
            })
            .collect();
        if wrapped {
            lines.insert(1, "  row 0 continued".to_string());
        }
        table.borrow_mut().set_text(lines.join("\n"));
    };
    layout(&table, 6, true);
    base.prepare_start();
    base.after_terminal_start(&mut terminal);
    base.do_render(&mut terminal);
    base.set_scrollback_replay_hold(ScrollbackReplayHold::On);

    let mut seen: Vec<String> = Vec::new();
    let record_seen = |terminal: &CountingTerminal, seen: &mut Vec<String>| {
        for row in screen_rows(terminal) {
            if !row.trim().is_empty() {
                let key = row_key(&row);
                if !seen.contains(&key) {
                    seen.push(key);
                }
            }
        }
    };
    record_seen(&terminal, &mut seen);
    for tick in 1..=6usize {
        header.borrow_mut().set_text(format!("card header {tick}"));
        layout(&table, 6 + tick, tick < 2);
        base.do_render(&mut terminal);
        record_seen(&terminal, &mut seen);
        let painted = buffer_rows(&terminal);
        let buffer_keys: Vec<String> = painted.iter().map(|row| row_key(row)).collect();
        for key in &seen {
            assert!(
                buffer_keys.contains(key),
                "tick {tick}: {key} seen on screen is missing from the buffer"
            );
        }
    }
    assert_eq!(
        base.scrollback_replays(),
        0,
        "held: no replay during the turn"
    );
    let rows = buffer_rows(&terminal);
    let table_keys: Vec<String> = rows
        .iter()
        .map(|row| row_key(row))
        .filter(|key| key.starts_with("row "))
        .collect();
    for key in &table_keys {
        assert_eq!(
            table_keys
                .iter()
                .filter(|candidate| *candidate == key)
                .count(),
            1,
            "no table row reaches the buffer twice: {key}"
        );
    }
}

/// senpi#3669 case 2/3: an insertion above the viewport is detected past identical rows
/// longer than twice the screen height, without re-pushing the repeated rows.
#[test]
fn detects_insertion_above_past_identical_rows() {
    let mut terminal = CountingTerminal::new(60, 13);
    let mut base = TuiBase::new();
    base.set_mux_detector(Box::new(|| false));
    let transcript = Rc::new(RefCell::new(Container::new()));
    let eval_output = text("eval line 0");
    transcript.borrow_mut().add_child(eval_output.clone());
    transcript.borrow_mut().add_child(text("card footer"));
    transcript.borrow_mut().add_child(text(
        &(0..30).map(|_| "same row").collect::<Vec<_>>().join("\n"),
    ));
    base.add_child(transcript);
    let status = text("Running eval (0s)");
    base.add_child(status.clone());
    let mut panel = vec!["btw: QUESTION".to_string()];
    panel.extend((0..9).map(|index| format!("answer {index}")));
    base.add_child(text(&panel.join("\n")));
    base.add_child(text("> editor"));
    base.prepare_start();
    base.after_terminal_start(&mut terminal);
    base.do_render(&mut terminal);
    base.set_scrollback_replay_hold(ScrollbackReplayHold::On);

    let mut eval_lines = vec!["eval line 0".to_string()];
    for second in 1..=10usize {
        eval_lines.push(format!("eval line {second}"));
        eval_output.borrow_mut().set_text(eval_lines.join("\n"));
        status
            .borrow_mut()
            .set_text(format!("Running eval ({second}s)"));
        base.do_render(&mut terminal);
    }

    let rows = buffer_rows(&terminal);
    let unique: Vec<&String> = rows
        .iter()
        .filter(|row| row.as_str() != "same row")
        .collect();
    for (index, row) in unique.iter().enumerate() {
        assert!(
            !unique[..index].contains(row),
            "duplicate row {row:?} in {:?}",
            &rows[..10]
        );
    }
    assert_eq!(
        count_exact(&rows, "same row"),
        30,
        "the repeated rows are not pushed again"
    );
}

/// Row 46 case: no row crossed the old viewport top, so unchanged scrollback rows must not
/// be re-emitted.
#[test]
fn does_not_reemit_unchanged_scrollback_rows_when_top_row_disappears() {
    let mut terminal = CountingTerminal::new(60, 12);
    let mut base = TuiBase::new();
    base.set_mux_detector(Box::new(|| false));
    let header = text("card header 0");
    let spinner: Rc<RefCell<dyn Component>> = text("spinner line");
    let body_rows: Vec<String> = std::iter::once("alpha row".to_string())
        .chain((0..10).map(|index| format!("live {index}")))
        .collect();
    let body = text(&body_rows.join("\n"));
    base.add_child(header.clone());
    base.add_child(text(
        &(0..4)
            .map(|index| format!("above {index}"))
            .collect::<Vec<_>>()
            .join("\n"),
    ));
    base.add_child(spinner.clone());
    base.add_child(body.clone());
    base.prepare_start();
    base.after_terminal_start(&mut terminal);
    base.do_render(&mut terminal);
    base.set_scrollback_replay_hold(ScrollbackReplayHold::On);

    header.borrow_mut().set_text("card header 1");
    base.remove_child(&spinner);
    let mut next_body = body_rows.clone();
    next_body.push("live 10".to_string());
    body.borrow_mut().set_text(next_body.join("\n"));
    base.do_render(&mut terminal);

    let rows = buffer_rows(&terminal);
    for row in ["above 0", "above 1", "above 2", "above 3", "alpha row"] {
        assert_eq!(count_exact(&rows, row), 1, "{row} reaches the buffer once");
    }
}
