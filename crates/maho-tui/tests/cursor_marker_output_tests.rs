//! Port of senpi `packages/tui/test/cursor-marker-output.test.ts` (senpi dcd3af13c7, in
//! 0343cc87c): cursor metadata must never reach the terminal, even for rows that do not own the
//! cursor.

use std::cell::RefCell;
use std::rc::Rc;

use maho_test_support::vterm::VirtualTerminal;
use maho_tui::terminal::{InputHandler, ResizeHandler, Terminal, TerminalError};
use maho_tui::tui::{CURSOR_MARKER, Component};
use maho_tui::tui_alt_screen::TuiAltScreen;
use maho_tui::tui_main_screen::TuiMainScreen;

struct RecordingTerminal {
    inner: VirtualTerminal,
    output: String,
}

impl RecordingTerminal {
    fn new(columns: u16, rows: u16) -> Self {
        let mut inner = VirtualTerminal::new(columns, rows);
        inner.start();
        Self {
            inner,
            output: String::new(),
        }
    }

    fn viewport(&self) -> Vec<String> {
        self.inner.viewport()
    }

    fn cursor_position(&self) -> (u16, u16) {
        let cursor = self.inner.cursor_position();
        (cursor.x, cursor.y)
    }
}

impl Terminal for RecordingTerminal {
    fn start(&mut self, _on_input: InputHandler, _on_resize: ResizeHandler) {}
    fn stop(&mut self) -> Result<(), TerminalError> {
        Ok(())
    }
    fn drain_input(&mut self, _max_ms: u64, _idle_ms: u64) {}
    fn write(&mut self, data: &str) {
        self.output.push_str(data);
        self.inner.write(data);
    }
    fn columns(&self) -> u16 {
        self.inner.columns()
    }
    fn rows(&self) -> u16 {
        self.inner.rows()
    }
    fn kitty_protocol_active(&self) -> bool {
        true
    }
    fn move_by(&mut self, lines: i64) {
        if lines > 0 {
            self.write(&format!("\x1b[{lines}B"));
        } else if lines < 0 {
            self.write(&format!("\x1b[{}A", -lines));
        }
    }
    fn hide_cursor(&mut self) {
        self.write("\x1b[?25l");
    }
    fn show_cursor(&mut self) {
        self.write("\x1b[?25h");
    }
    fn clear_line(&mut self) {
        self.write("\x1b[K");
    }
    fn clear_from_cursor(&mut self) {
        self.write("\x1b[J");
    }
    fn clear_screen(&mut self) {
        self.write("\x1b[2J\x1b[H");
    }
    fn set_title(&mut self, title: &str) {
        self.write(&format!("\x1b]0;{title}\x07"));
    }
    fn set_progress(&mut self, _active: bool) {}
}

struct Lines(Rc<RefCell<Vec<String>>>);

impl Component for Lines {
    fn render(&mut self, _width: usize) -> Vec<String> {
        self.0.borrow().clone()
    }
}

trait Screen {
    fn mount(&mut self, component: Rc<RefCell<dyn Component>>, show_hardware_cursor: bool);
    fn start(&mut self, terminal: &mut RecordingTerminal);
    fn render(&mut self, terminal: &mut RecordingTerminal);
    fn stop(&mut self, terminal: &mut RecordingTerminal);
}

impl Screen for TuiMainScreen {
    fn mount(&mut self, component: Rc<RefCell<dyn Component>>, show_hardware_cursor: bool) {
        self.base.set_mux_detector(Box::new(|| false));
        self.base.set_show_hardware_cursor(show_hardware_cursor);
        self.base.add_child(component);
    }

    fn start(&mut self, terminal: &mut RecordingTerminal) {
        self.base.prepare_start();
        self.base.after_terminal_start(terminal);
    }

    fn render(&mut self, terminal: &mut RecordingTerminal) {
        self.do_render(terminal);
    }

    fn stop(&mut self, terminal: &mut RecordingTerminal) {
        self.base.begin_stop(terminal);
        self.before_terminal_stop(terminal);
        self.base.finish_stop_output(terminal, false);
        self.base.reset_for_stop();
    }
}

impl Screen for TuiAltScreen {
    fn mount(&mut self, component: Rc<RefCell<dyn Component>>, show_hardware_cursor: bool) {
        self.base.set_mux_detector(Box::new(|| false));
        self.base.set_show_hardware_cursor(show_hardware_cursor);
        self.set_layout_root(Some(component));
    }

    fn start(&mut self, terminal: &mut RecordingTerminal) {
        self.base.prepare_start();
        self.before_terminal_start(terminal, false, false);
        self.base.after_terminal_start(terminal);
    }

    fn render(&mut self, terminal: &mut RecordingTerminal) {
        self.do_render(terminal);
    }

    fn stop(&mut self, terminal: &mut RecordingTerminal) {
        self.base.begin_stop(terminal);
        self.before_terminal_stop(terminal, false);
        self.base.finish_stop_output(terminal, false);
        self.after_terminal_stop(terminal, false);
        self.base.reset_for_stop();
    }
}

macro_rules! screen_cursor_marker_tests {
    ($name:ident, $screen:ty) => {
        mod $name {
            use super::*;

            #[test]
            fn keeps_the_first_cursor_on_the_lowest_marked_row_and_strips_all_other_markers() {
                let mut terminal = RecordingTerminal::new(40, 2);
                let mut screen = <$screen>::new();
                let link = "\x1b]8;;https://example.org\x07label\x1b]8;;\x07";
                let prefix = "\x1b[31m界🙂\x1b[0m";
                let lines = Rc::new(RefCell::new(vec![
                    format!("history{CURSOR_MARKER}"),
                    format!("{link}{CURSOR_MARKER}\x1b[7m!\x1b[27m"),
                    format!(
                        "{prefix}{CURSOR_MARKER}\x1b[7mx\x1b[27m{CURSOR_MARKER}y{CURSOR_MARKER}"
                    ),
                ]));
                screen.mount(Rc::new(RefCell::new(Lines(Rc::clone(&lines)))), true);
                screen.start(&mut terminal);
                screen.render(&mut terminal);
                assert!(!terminal.output.contains(CURSOR_MARKER));
                assert!(terminal.output.contains(&format!("{link}\x1b[7m!\x1b[27m")));
                assert!(terminal.output.contains(&format!("{prefix}xy")));
                assert_eq!(terminal.viewport(), vec!["label!", "界🙂xy"]);
                assert_eq!(terminal.cursor_position(), (4, 1));
                screen.stop(&mut terminal);
                terminal.inner.stop();
                assert!(!terminal.output.contains(CURSOR_MARKER));
                assert!(terminal.output.contains("history"));
            }

            #[test]
            fn strips_stale_markers_on_differential_and_appended_rows_without_removing_a_software_cursor()
             {
                let mut terminal = RecordingTerminal::new(40, 4);
                let mut screen = <$screen>::new();
                let lines = Rc::new(RefCell::new(vec![
                    "steady".to_string(),
                    "before".to_string(),
                ]));
                screen.mount(Rc::new(RefCell::new(Lines(Rc::clone(&lines)))), false);
                screen.start(&mut terminal);
                screen.render(&mut terminal);
                terminal.output.clear();
                lines.borrow_mut()[1] =
                    format!("new{CURSOR_MARKER}\x1b[7mx\x1b[27m{CURSOR_MARKER}");
                screen.render(&mut terminal);
                assert!(!terminal.output.contains(CURSOR_MARKER));
                assert!(terminal.output.contains("new\x1b[7mx\x1b[27m"));
                assert!(!terminal.output.contains("steady"));

                terminal.output.clear();
                lines
                    .borrow_mut()
                    .push(format!("tail{CURSOR_MARKER}z{CURSOR_MARKER}"));
                screen.render(&mut terminal);
                assert!(!terminal.output.contains(CURSOR_MARKER));
                assert!(terminal.output.contains("tailz"));
                assert_eq!(
                    terminal.viewport(),
                    vec!["steady", "newx", "tailz", ""]
                );

                terminal.output.clear();
                lines.borrow_mut()[2] = format!("tail{CURSOR_MARKER}z");
                screen.render(&mut terminal);
                assert_eq!(
                    terminal.output, "",
                    "removing only a stale marker must not repaint the row"
                );
                screen.stop(&mut terminal);
            }
        }
    };
}

screen_cursor_marker_tests!(main_screen, TuiMainScreen);
screen_cursor_marker_tests!(alt_screen, TuiAltScreen);

#[test]
fn main_screen_strips_offscreen_markers_even_when_no_visible_row_requests_a_cursor() {
    let mut terminal = RecordingTerminal::new(40, 2);
    let mut screen = TuiMainScreen::new();
    let prompt = "\x1b]133;A\x07";
    let lines = Rc::new(RefCell::new(vec![
        format!("{prompt}old{CURSOR_MARKER}"),
        "first".to_string(),
        "last".to_string(),
    ]));
    screen.mount(Rc::new(RefCell::new(Lines(Rc::clone(&lines)))), true);
    screen.start(&mut terminal);
    screen.render(&mut terminal);
    assert!(!terminal.output.contains(CURSOR_MARKER));
    assert!(terminal.output.contains(&format!("{prompt}old")));
    assert_eq!(terminal.viewport(), vec!["first", "last"]);
    screen.stop(&mut terminal);
}
