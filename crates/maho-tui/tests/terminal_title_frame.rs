//! senpi `packages/tui/test/terminal-title-frame.test.ts`.
//!
//! Contract: a window title set while the TUI runs reaches the terminal with the next render, inside that frame's
//! synchronized update, or alone when the render writes no frame. A render writes only the latest title and never one
//! the terminal already shows, the frame's other bytes stay as they were, and a stop writes a pending title at once.

use std::cell::RefCell;
use std::rc::Rc;

use maho_tui::terminal::{InputHandler, ResizeHandler, Terminal, TerminalError};
use maho_tui::tui::{Component, TuiBase};
use maho_tui::tui_alt_screen::TuiAltScreen;

const BSU: &str = "\x1b[?2026h";
const ESU: &str = "\x1b[?2026l";
const OSC0: &str = "\x1b]0;";
/// An instant long after the TUI's last render, so a frame it requests is due at once.
const NOW_MS: u64 = 1_000;

fn osc0(title: &str) -> String {
    format!("{OSC0}{title}\x07")
}

#[derive(Default)]
struct TitleTerminal {
    log: Vec<String>,
    titles_outside_frames: Vec<String>,
}

impl Terminal for TitleTerminal {
    fn start(&mut self, _on_input: InputHandler, _on_resize: ResizeHandler) {}
    fn stop(&mut self) -> Result<(), TerminalError> {
        Ok(())
    }
    fn drain_input(&mut self, _max_ms: u64, _idle_ms: u64) {}
    fn write(&mut self, data: &str) {
        self.log.push(data.to_owned());
    }
    fn columns(&self) -> u16 {
        40
    }
    fn rows(&self) -> u16 {
        8
    }
    fn kitty_protocol_active(&self) -> bool {
        true
    }
    fn move_by(&mut self, _lines: i64) {}
    fn hide_cursor(&mut self) {
        self.write("\x1b[?25l");
    }
    fn show_cursor(&mut self) {
        self.write("\x1b[?25h");
    }
    fn clear_line(&mut self) {}
    fn clear_from_cursor(&mut self) {}
    fn clear_screen(&mut self) {}
    fn set_title(&mut self, title: &str) {
        self.log.push(osc0(title));
        self.titles_outside_frames.push(title.to_owned());
    }
    fn set_progress(&mut self, _active: bool) {}
}

struct Lines(Rc<RefCell<Vec<String>>>);

impl Component for Lines {
    fn render(&mut self, _width: usize) -> Vec<String> {
        self.0.borrow().clone()
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Regular,
    Fullscreen,
}

enum Screen {
    Regular(Box<TuiBase>),
    Fullscreen(Box<TuiAltScreen>),
}

impl Screen {
    fn render(&mut self, terminal: &mut TitleTerminal) {
        match self {
            Self::Regular(base) => base.do_render(terminal),
            Self::Fullscreen(alt) => alt.do_render(terminal),
        }
    }

    fn set_title(&mut self, terminal: &mut TitleTerminal, title: &str) {
        match self {
            Self::Regular(base) => base.set_title(terminal, title, NOW_MS),
            Self::Fullscreen(alt) => alt.base.set_title(terminal, title, NOW_MS),
        }
    }

    fn take_due_render(&mut self) -> bool {
        match self {
            Self::Regular(base) => base.take_due_render(NOW_MS),
            Self::Fullscreen(alt) => alt.base.take_due_render(NOW_MS),
        }
    }
}

struct Started {
    terminal: TitleTerminal,
    lines: Rc<RefCell<Vec<String>>>,
    screen: Screen,
}

impl Started {
    fn new(mode: Mode) -> Self {
        let mut terminal = TitleTerminal::default();
        let lines = Rc::new(RefCell::new(vec!["one".to_owned()]));
        let content: Rc<RefCell<dyn Component>> = Rc::new(RefCell::new(Lines(Rc::clone(&lines))));
        let mut screen = match mode {
            Mode::Regular => {
                let mut base = TuiBase::new();
                base.set_mux_detector(Box::new(|| false));
                base.add_child(content);
                base.prepare_start();
                base.after_terminal_start(&mut terminal);
                Screen::Regular(Box::new(base))
            }
            Mode::Fullscreen => {
                let mut alt = TuiAltScreen::new();
                alt.set_layout_root(Some(content));
                alt.before_terminal_start(&mut terminal, false, false);
                Screen::Fullscreen(Box::new(alt))
            }
        };
        screen.render(&mut terminal);
        terminal.log.clear();
        Self {
            terminal,
            lines,
            screen,
        }
    }

    fn show(&mut self, rows: &[&str]) {
        *self.lines.borrow_mut() = rows.iter().map(|row| (*row).to_owned()).collect();
    }

    fn set_title(&mut self, title: &str) {
        self.screen.set_title(&mut self.terminal, title);
    }

    fn render(&mut self) {
        self.screen.render(&mut self.terminal);
    }
}

fn titles_in(writes: &[String]) -> Vec<String> {
    let text = writes.concat();
    let mut titles = Vec::new();
    let mut from = 0;
    while let Some(found) = text[from..].find(OSC0) {
        let start = from + found + OSC0.len();
        let end = text[start..]
            .find('\x07')
            .map_or(text.len(), |offset| start + offset);
        titles.push(text[start..end].to_owned());
        from = start;
    }
    titles
}

fn writes_a_title_inside_the_next_frame_and_leaves_its_other_bytes_as_they_were(mode: Mode) {
    let mut titled = Started::new(mode);
    let mut plain = Started::new(mode);

    titled.set_title("senpi - one");
    titled.show(&["two"]);
    plain.show(&["two"]);
    titled.render();
    plain.render();

    assert!(titled.terminal.titles_outside_frames.is_empty());
    let carrying: Vec<&String> = titled
        .terminal
        .log
        .iter()
        .filter(|write| write.contains(OSC0))
        .collect();
    assert_eq!(carrying.len(), 1, "{:?}", titled.terminal.log);
    let frame = carrying[0];
    assert!(frame.starts_with(BSU) && frame.ends_with(ESU), "{frame:?}");
    assert_eq!(titles_in(&titled.terminal.log), ["senpi - one"]);
    let without_title: Vec<String> = titled
        .terminal
        .log
        .iter()
        .map(|write| write.replace(&osc0("senpi - one"), ""))
        .collect();
    assert_eq!(without_title, plain.terminal.log);
}

fn writes_only_the_latest_title_of_a_render_and_none_the_terminal_already_shows(mode: Mode) {
    let mut ui = Started::new(mode);
    ui.set_title("first");
    ui.show(&["two"]);
    ui.render();
    ui.terminal.log.clear();

    ui.set_title("second");
    ui.set_title("third");
    ui.show(&["three"]);
    ui.render();
    ui.set_title("third");
    ui.show(&["four"]);
    ui.render();
    ui.set_title("fourth");
    ui.set_title("third");
    ui.show(&["five"]);
    ui.render();

    assert_eq!(titles_in(&ui.terminal.log), ["third"]);
    assert!(ui.terminal.titles_outside_frames.is_empty());
}

fn writes_a_title_alone_with_the_render_it_requests_when_no_frame_is_due(mode: Mode) {
    let mut ui = Started::new(mode);

    ui.set_title("idle");
    assert!(
        ui.terminal.log.is_empty(),
        "a title is written with a render, not at once: {:?}",
        ui.terminal.log
    );
    assert!(
        ui.screen.take_due_render(),
        "setting a title requests a render"
    );
    ui.render();

    assert_eq!(ui.terminal.titles_outside_frames, ["idle"]);
    assert_eq!(titles_in(&ui.terminal.log), ["idle"]);
    assert!(
        ui.terminal.log.iter().all(|write| !write.contains(BSU)),
        "no frame was due: {:?}",
        ui.terminal.log
    );
}

#[test]
fn regular_writes_a_title_inside_the_next_frame_and_leaves_its_other_bytes_as_they_were() {
    writes_a_title_inside_the_next_frame_and_leaves_its_other_bytes_as_they_were(Mode::Regular);
}

#[test]
fn fullscreen_writes_a_title_inside_the_next_frame_and_leaves_its_other_bytes_as_they_were() {
    writes_a_title_inside_the_next_frame_and_leaves_its_other_bytes_as_they_were(Mode::Fullscreen);
}

#[test]
fn regular_writes_only_the_latest_title_of_a_render_and_none_the_terminal_already_shows() {
    writes_only_the_latest_title_of_a_render_and_none_the_terminal_already_shows(Mode::Regular);
}

#[test]
fn fullscreen_writes_only_the_latest_title_of_a_render_and_none_the_terminal_already_shows() {
    writes_only_the_latest_title_of_a_render_and_none_the_terminal_already_shows(Mode::Fullscreen);
}

#[test]
fn regular_writes_a_title_alone_with_the_render_it_requests_when_no_frame_is_due() {
    writes_a_title_alone_with_the_render_it_requests_when_no_frame_is_due(Mode::Regular);
}

#[test]
fn fullscreen_writes_a_title_alone_with_the_render_it_requests_when_no_frame_is_due() {
    writes_a_title_alone_with_the_render_it_requests_when_no_frame_is_due(Mode::Fullscreen);
}

#[test]
fn writes_a_pending_title_first_at_stop_at_once_while_stopped_and_again_after_a_restart() {
    let mut terminal = TitleTerminal::default();
    let lines = Rc::new(RefCell::new(vec!["one".to_owned()]));
    let mut base = TuiBase::new();
    base.set_mux_detector(Box::new(|| false));
    base.add_child(Rc::new(RefCell::new(Lines(Rc::clone(&lines)))));
    base.prepare_start();
    base.after_terminal_start(&mut terminal);
    base.do_render(&mut terminal);
    base.set_title(&mut terminal, "shown", NOW_MS);
    *lines.borrow_mut() = vec!["two".to_owned()];
    base.do_render(&mut terminal);
    base.set_title(&mut terminal, "pending", NOW_MS);
    terminal.log.clear();

    base.begin_stop(&mut terminal);
    assert_eq!(terminal.log.first(), Some(&osc0("pending")));
    assert_eq!(terminal.titles_outside_frames, ["pending"]);

    base.finish_stop_output(&mut terminal, true);
    base.reset_for_stop();
    base.set_title(&mut terminal, "pending", NOW_MS);
    assert_eq!(terminal.titles_outside_frames, ["pending", "pending"]);

    base.prepare_start();
    base.after_terminal_start(&mut terminal);
    base.do_render(&mut terminal);
    terminal.log.clear();
    base.set_title(&mut terminal, "pending", NOW_MS);
    *lines.borrow_mut() = vec!["three".to_owned()];
    base.do_render(&mut terminal);
    assert_eq!(titles_in(&terminal.log), ["pending"]);
    assert_eq!(terminal.titles_outside_frames, ["pending", "pending"]);
}
