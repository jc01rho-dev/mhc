//! senpi `TuiBase.start`/`stop`, terminal protocol reply consumption, terminal color queries, and
//! the alt-screen focus-report branch of `handleViewportInput`.

use std::cell::RefCell;
use std::rc::Rc;

use maho_tui::components::text::Text;
use maho_tui::process_env::with_overrides;
use maho_tui::program_status::{ProgramStatus, ProgramStatusState, encode_program_status};
use maho_tui::terminal::{InputHandler, ResizeHandler, Terminal, TerminalError};
use maho_tui::terminal_colors::{RgbColor, TerminalColorScheme};
use maho_tui::tui::{
    Component, TuiBase, frame_line_bytes, leaves_default_state, row_from_default_state,
};
use maho_tui::tui_alt_screen::TuiAltScreen;

#[derive(Default)]
struct RecordingTerminal {
    out: String,
}

impl Terminal for RecordingTerminal {
    fn start(&mut self, _on_input: InputHandler, _on_resize: ResizeHandler) {}
    fn stop(&mut self) -> Result<(), TerminalError> {
        Ok(())
    }
    fn drain_input(&mut self, _max_ms: u64, _idle_ms: u64) {}
    fn write(&mut self, data: &str) {
        self.out.push_str(data);
    }
    fn columns(&self) -> u16 {
        80
    }
    fn rows(&self) -> u16 {
        24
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
    fn set_title(&mut self, _title: &str) {}
    fn set_progress(&mut self, _active: bool) {}
}

struct Recorder(Rc<RefCell<Vec<String>>>);
impl Component for Recorder {
    fn render(&mut self, _width: usize) -> Vec<String> {
        Vec::new()
    }
    fn handle_input(&mut self, data: &str) {
        self.0.borrow_mut().push(data.to_owned());
    }
    fn has_input_handler(&self) -> bool {
        true
    }
}

fn focused_recorder(base: &mut TuiBase) -> Rc<RefCell<Vec<String>>> {
    let seen = Rc::new(RefCell::new(Vec::new()));
    let component: Rc<RefCell<dyn Component>> = Rc::new(RefCell::new(Recorder(seen.clone())));
    base.set_focus(Some(component));
    seen
}

#[test]
fn start_hides_cursor_and_enables_tmux_focus_reporting_only_under_tmux() {
    with_overrides(&[("TMUX", Some("/tmp/tmux-1/default,1,0"))], || {
        let mut base = TuiBase::new();
        let mut terminal = RecordingTerminal::default();
        base.prepare_start();
        base.after_terminal_start(&mut terminal);
        assert!(
            terminal.out.starts_with("\x1b[?1004h\x1b[?25l"),
            "{:?}",
            terminal.out
        );
    });
    with_overrides(&[("TMUX", None)], || {
        let mut base = TuiBase::new();
        let mut terminal = RecordingTerminal::default();
        base.prepare_start();
        base.after_terminal_start(&mut terminal);
        assert!(!terminal.out.contains("\x1b[?1004h"));
        assert!(terminal.out.starts_with("\x1b[?25l"));
    });
}

#[test]
fn stop_parks_cursor_below_the_last_frame_and_shows_it() {
    with_overrides(&[("TMUX", None)], || {
        let mut base = TuiBase::new();
        let mut terminal = RecordingTerminal::default();
        {
            let mut state = base.state.borrow_mut();
            state.replace_previous_lines(vec!["a".into(), "b".into(), "c".into()]);
            state.hardware_cursor_row = 1;
        }
        base.begin_stop(&mut terminal);
        base.finish_stop_output(&mut terminal, false);
        assert_eq!(terminal.out, "\x1b[2B\r\n\x1b[?25h");
    });
}

#[test]
fn stop_with_preserved_screen_only_shows_the_cursor() {
    with_overrides(&[("TMUX", None)], || {
        let mut base = TuiBase::new();
        let mut terminal = RecordingTerminal::default();
        base.state
            .borrow_mut()
            .replace_previous_lines(vec!["a".into()]);
        base.begin_stop(&mut terminal);
        base.finish_stop_output(&mut terminal, true);
        assert_eq!(terminal.out, "\x1b[?25h");
    });
}

#[test]
fn cell_size_reply_updates_cell_dimensions_without_reaching_focus() {
    let previous = maho_tui::terminal_image::get_cell_dimensions();
    let mut base = TuiBase::new();
    let seen = focused_recorder(&mut base);
    base.handle_terminal_input("\x1b[6;20;10t", false);
    let dimensions = maho_tui::terminal_image::get_cell_dimensions();
    maho_tui::terminal_image::set_cell_dimensions(previous);
    assert_eq!((dimensions.width_px, dimensions.height_px), (10, 20));
    assert!(seen.borrow().is_empty());
}

#[test]
fn osc11_reply_settles_the_background_query_and_is_consumed() {
    let mut base = TuiBase::new();
    let mut terminal = RecordingTerminal::default();
    let seen = focused_recorder(&mut base);
    let ticket = base.query_terminal_colors(&mut terminal, 100, 0);
    assert!(terminal.out.starts_with("\x1b]10;?\x07\x1b]11;?\x07"));
    assert!(terminal.out.ends_with("\x1b[c"));
    assert!(ticket.result().is_none());
    base.handle_terminal_input("\x1b]11;rgb:ffff/ffff/ffff\x07", false);
    assert!(ticket.result().is_none());
    base.handle_terminal_input("\x1b[?62;22c", false);
    assert_eq!(
        ticket.result().and_then(|colors| colors.background),
        Some(RgbColor {
            r: 255,
            g: 255,
            b: 255
        })
    );
    assert!(seen.borrow().is_empty());
}

#[test]
fn osc11_reply_without_an_outstanding_query_reaches_focus() {
    let mut base = TuiBase::new();
    let seen = focused_recorder(&mut base);
    base.handle_terminal_input("\x1b]11;rgb:ffff/ffff/ffff\x07", false);
    assert_eq!(seen.borrow().len(), 1);
}

#[test]
fn terminal_query_settles_empty_after_its_timeout() {
    let mut base = TuiBase::new();
    let mut terminal = RecordingTerminal::default();
    let ticket = base.query_terminal_color_scheme(&mut terminal, 100, 0);
    assert_eq!(terminal.out, "\x1b[?996n");
    base.poll_terminal_queries(99);
    assert_eq!(ticket.result(), None);
    base.poll_terminal_queries(100);
    assert_eq!(ticket.result(), Some(None));
}

#[test]
fn color_scheme_report_settles_query_and_notifies_listeners() {
    let mut base = TuiBase::new();
    let mut terminal = RecordingTerminal::default();
    let reports = Rc::new(RefCell::new(Vec::new()));
    let captured = reports.clone();
    base.on_terminal_color_scheme_change(Box::new(move |scheme| {
        captured.borrow_mut().push(scheme)
    }));
    let ticket = base.query_terminal_color_scheme(&mut terminal, 100, 0);
    let seen = focused_recorder(&mut base);
    base.handle_terminal_input("\x1b[?997;2n", false);
    assert_eq!(ticket.result(), Some(Some(TerminalColorScheme::Light)));
    assert_eq!(*reports.borrow(), [TerminalColorScheme::Light]);
    assert!(seen.borrow().is_empty());
}

#[test]
fn color_scheme_notifications_toggle_only_while_running() {
    let mut base = TuiBase::new();
    let mut terminal = RecordingTerminal::default();
    base.set_terminal_color_scheme_notifications(true, &mut terminal);
    assert_eq!(terminal.out, "\x1b[?2031h");
    base.begin_stop(&mut terminal);
    assert_eq!(terminal.out, "\x1b[?2031h\x1b[?2031l");
    base.set_terminal_color_scheme_notifications(false, &mut terminal);
    assert_eq!(terminal.out, "\x1b[?2031h\x1b[?2031l");
}

#[test]
fn main_screen_consumes_tmux_focus_events() {
    let mut base = TuiBase::new();
    let seen = focused_recorder(&mut base);
    base.handle_terminal_input("\x1b[I", false);
    base.handle_terminal_input("\x1b[Ox", false);
    assert_eq!(*seen.borrow(), ["x"]);
}

#[test]
fn alt_screen_consumes_focus_reports_before_the_editor() {
    let mut alt = TuiAltScreen::new();
    let root: Rc<RefCell<dyn Component>> = Rc::new(RefCell::new(Text::with_padding("doc", 0, 0)));
    alt.set_layout_root(Some(root));
    let seen = focused_recorder(&mut alt.base);
    alt.handle_terminal_input("\x1b[I", false);
    alt.handle_terminal_input("\x1b[O", false);
    assert!(seen.borrow().is_empty());
    alt.handle_terminal_input("k", false);
    assert_eq!(*seen.borrow(), ["k"]);
}

#[test]
fn alt_screen_focus_out_drops_an_active_drag_selection() {
    let mut alt = TuiAltScreen::new();
    let root: Rc<RefCell<dyn Component>> =
        Rc::new(RefCell::new(Text::with_padding("hello world", 0, 0)));
    alt.set_layout_root(Some(root));
    let mut terminal = RecordingTerminal::default();
    alt.before_terminal_start(&mut terminal, true, false);
    alt.do_render(&mut terminal);
    assert!(alt.handle_mouse_input("\x1b[<0;1;1M", 0, &mut terminal));
    assert!(alt.handle_mouse_input("\x1b[<32;6;1M", 1, &mut terminal));
    assert!(alt.has_active_selection());
    assert!(alt.handle_mouse_input("\x1b[O", 2, &mut terminal));
    assert!(!alt.has_active_selection());
}

struct LinesComponent(Rc<RefCell<Vec<String>>>);

impl Component for LinesComponent {
    fn render(&mut self, _width: usize) -> Vec<String> {
        self.0.borrow().clone()
    }
}

#[test]
fn frame_line_bytes_track_cjk_tail_replacements_growth_shrink_and_stop() {
    let mut base = TuiBase::new();
    let mut terminal = RecordingTerminal::default();
    let lines = Rc::new(RefCell::new(vec![
        "한글 첫 줄".to_owned(),
        "漢字 둘째 줄".to_owned(),
    ]));
    base.add_child(Rc::new(RefCell::new(LinesComponent(Rc::clone(&lines)))));
    base.prepare_start();
    base.after_terminal_start(&mut terminal);

    let frames = [
        vec!["한글 첫 줄", "漢字 둘째 줄"],
        vec!["한글 첫 줄", "漢字 둘째 줄", "꼬리 가"],
        vec!["한글 첫 줄", "漢字 둘째 줄", "꼬리 나다라 漢"],
        vec!["한글 첫 줄", "漢字 둘째 줄", "꼬리 나다라 漢", "새 줄 🙂"],
        vec!["한글 첫 줄"],
    ];
    for frame in frames {
        *lines.borrow_mut() = frame.into_iter().map(str::to_owned).collect();
        base.do_render(&mut terminal);
        let expected: usize = base
            .state
            .borrow()
            .previous_lines()
            .iter()
            .map(|line| frame_line_bytes(line))
            .sum();
        assert!(expected > 0);
        assert_eq!(base.previous_lines_bytes(), expected);
    }

    base.reset_for_stop();
    assert_eq!(base.previous_lines_bytes(), 0);
}

/// Records writes into `out` with a terminal size a test can change.
struct SizedTerminal {
    out: String,
    columns: u16,
    rows: u16,
}

impl SizedTerminal {
    fn new(columns: u16, rows: u16) -> Self {
        Self {
            out: String::new(),
            columns,
            rows,
        }
    }
}

impl Terminal for SizedTerminal {
    fn start(&mut self, _on_input: InputHandler, _on_resize: ResizeHandler) {}
    fn stop(&mut self) -> Result<(), TerminalError> {
        Ok(())
    }
    fn drain_input(&mut self, _max_ms: u64, _idle_ms: u64) {}
    fn write(&mut self, data: &str) {
        self.out.push_str(data);
    }
    fn columns(&self) -> u16 {
        self.columns
    }
    fn rows(&self) -> u16 {
        self.rows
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
    fn set_title(&mut self, _title: &str) {}
    fn set_progress(&mut self, _active: bool) {}
}

/// senpi#9133: an empty first frame still commits its size, so the frame after it is not
/// mistaken for a first render and a painted screen is never left over it.
#[test]
fn an_empty_frame_still_commits_its_size() {
    let mut base = TuiBase::new();
    let mut terminal = SizedTerminal::new(20, 3);
    let lines = Rc::new(RefCell::new(Vec::<String>::new()));
    base.add_child(Rc::new(RefCell::new(LinesComponent(Rc::clone(&lines)))));
    base.prepare_start();
    base.after_terminal_start(&mut terminal);

    // The first, empty frame is painted: `full_render` always carries its frame markers.
    terminal.out.clear();
    base.do_render(&mut terminal);
    assert!(!terminal.out.is_empty(), "the first frame is painted");
    // Painting the same empty frame again writes nothing: the first one committed its size.
    terminal.out.clear();
    base.do_render(&mut terminal);
    assert!(terminal.out.is_empty(), "{:?}", terminal.out);

    // Content paints, and the empty frame after it clears the rows it painted.
    *lines.borrow_mut() = vec!["one".to_owned(), "two".to_owned()];
    terminal.out.clear();
    base.do_render(&mut terminal);
    assert!(
        terminal.out.contains("one") && terminal.out.contains("two"),
        "{}",
        terminal.out
    );
    lines.borrow_mut().clear();
    terminal.out.clear();
    base.do_render(&mut terminal);
    assert!(
        terminal.out.contains("\x1b[2K"),
        "an emptied frame clears the rows it painted: {:?}",
        terminal.out
    );
    terminal.out.clear();
    base.do_render(&mut terminal);
    assert!(terminal.out.is_empty(), "{:?}", terminal.out);

    // Content after an empty frame is a diff, not a first render: the row joins the screen as it
    // is, without clearing it.
    *lines.borrow_mut() = vec!["three".to_owned()];
    terminal.out.clear();
    base.do_render(&mut terminal);
    assert!(terminal.out.contains("three"), "{}", terminal.out);
    assert!(!terminal.out.contains("\x1b[2J"), "{}", terminal.out);
    terminal.out.clear();
    base.do_render(&mut terminal);
    assert!(terminal.out.is_empty(), "{:?}", terminal.out);
}

#[test]
fn an_empty_first_frame_still_repaints_on_a_resize_or_a_forced_redraw() {
    let mut base = TuiBase::new();
    let mut terminal = SizedTerminal::new(20, 3);
    let lines = Rc::new(RefCell::new(Vec::<String>::new()));
    base.add_child(Rc::new(RefCell::new(LinesComponent(Rc::clone(&lines)))));
    base.prepare_start();
    base.after_terminal_start(&mut terminal);
    terminal.out.clear();
    base.do_render(&mut terminal);

    terminal.columns = 25;
    terminal.out.clear();
    base.do_render(&mut terminal);
    assert!(
        terminal.out.contains("\x1b[2J"),
        "a resize repaints the whole screen: {:?}",
        terminal.out
    );
    terminal.out.clear();
    base.do_render(&mut terminal);
    assert!(terminal.out.is_empty(), "{:?}", terminal.out);

    // The forced redraw path marks the size -1; it must repaint from a clean slate too.
    base.reset_forced_render_state();
    terminal.out.clear();
    base.do_render(&mut terminal);
    assert!(
        terminal.out.contains("\x1b[2J"),
        "a forced repaint clears the screen: {:?}",
        terminal.out
    );
    terminal.out.clear();
    base.do_render(&mut terminal);
    assert!(terminal.out.is_empty(), "{:?}", terminal.out);
}

#[test]
fn unchanged_prefix_reuses_the_held_total() {
    let mut base = TuiBase::new();
    let mut terminal = RecordingTerminal::default();
    let initial: Vec<String> = (0..10).map(|i| format!("line {i}")).collect();
    let lines = Rc::new(RefCell::new(initial));
    base.add_child(Rc::new(RefCell::new(LinesComponent(Rc::clone(&lines)))));
    base.prepare_start();
    base.after_terminal_start(&mut terminal);
    base.do_render(&mut terminal);

    lines.borrow_mut()[9] = "line 9 updated 한글 🙂".to_owned();
    base.do_render(&mut terminal);
    let expected: usize = base
        .state
        .borrow()
        .previous_lines()
        .iter()
        .map(|line| frame_line_bytes(line))
        .sum();
    assert_eq!(base.previous_lines_bytes(), expected);
}

fn working_status() -> ProgramStatus {
    ProgramStatus {
        state: ProgramStatusState::Working,
        kind: None,
        message: None,
    }
}

#[test]
fn program_status_writes_each_change_once_and_restores_a_transient_status_after_a_prompt() {
    let mut base = TuiBase::new();
    let mut terminal = RecordingTerminal::default();
    let working = working_status();
    let working_sequence = encode_program_status(Some(&working), Some("omo"));

    base.set_program_status(Some(&working), Some("omo"), &mut terminal);
    assert_eq!(terminal.out, working_sequence);
    // The same report is not published twice.
    base.set_program_status(Some(&working), Some("omo"), &mut terminal);
    assert_eq!(terminal.out, working_sequence);

    let lines = Rc::new(RefCell::new(vec!["\x1b]133;A\x07> prompt".to_owned()]));
    base.add_child(Rc::new(RefCell::new(LinesComponent(Rc::clone(&lines)))));
    base.prepare_start();
    base.after_terminal_start(&mut terminal);
    terminal.out.clear();
    base.do_render(&mut terminal);
    assert!(
        terminal
            .out
            .contains(&format!("{working_sequence}\x1b[?7h\x1b[?2026l")),
        "a frame that writes a prompt restores the transient working report: {:?}",
        terminal.out
    );
    // A non-transient report is not restored by a prompt start.
    let idle = ProgramStatus {
        state: ProgramStatusState::Idle,
        kind: None,
        message: None,
    };
    let idle_sequence = encode_program_status(Some(&idle), Some("omo"));
    base.set_program_status(Some(&idle), Some("omo"), &mut terminal);
    lines.borrow_mut().push("\x1b]133;A\x07> next".to_owned());
    terminal.out.clear();
    base.do_render(&mut terminal);
    assert!(
        !terminal.out.contains(&idle_sequence),
        "only working and blocked records are transient: {:?}",
        terminal.out
    );

    // Clearing writes once and is a no-op when nothing is active.
    let clear = encode_program_status(None, Some("omo"));
    terminal.out.clear();
    base.set_program_status(None, Some("omo"), &mut terminal);
    assert_eq!(terminal.out, clear);
    terminal.out.clear();
    base.set_program_status(None, Some("omo"), &mut terminal);
    assert!(terminal.out.is_empty());
}

#[test]
fn take_program_status_from_keeps_the_report_without_rewriting_it() {
    let mut previous = TuiBase::new();
    let mut previous_terminal = RecordingTerminal::default();
    let working = working_status();
    let working_sequence = encode_program_status(Some(&working), Some("omo"));
    previous.set_program_status(Some(&working), Some("omo"), &mut previous_terminal);
    assert_eq!(previous_terminal.out, working_sequence);

    let mut next = TuiBase::new();
    let mut next_terminal = RecordingTerminal::default();
    next.take_program_status_from(&mut previous);
    next.set_program_status(Some(&working), Some("omo"), &mut next_terminal);
    assert!(
        next_terminal.out.is_empty(),
        "the new renderer already holds the same report: {:?}",
        next_terminal.out
    );

    // The previous renderer gave its record away, so setting the same status there writes again.
    previous_terminal.out.clear();
    previous.set_program_status(Some(&working), Some("omo"), &mut previous_terminal);
    assert_eq!(previous_terminal.out, working_sequence);
}

#[test]
fn row_from_default_state_drops_only_a_reset_that_changes_nothing() {
    let reset = "\x1b[0m\x1b]8;;\x07";
    assert_eq!(
        row_from_default_state(&format!("plain text{reset}")),
        "plain text"
    );
    assert_eq!(
        row_from_default_state(&format!("\x1b[31mred{reset}")),
        "\x1b[31mred\x1b[0m"
    );
    assert_eq!(
        row_from_default_state(&format!("\x1b[31mred\x1b[0m{reset}")),
        "\x1b[31mred\x1b[0m"
    );
    // A hyperlink or another escape keeps the whole segment reset.
    let linked = format!("\x1b]8;;https://example.com\x07link\x1b]8;;\x07{reset}");
    assert_eq!(row_from_default_state(&linked), linked);
    assert!(leaves_default_state(&format!("plain{reset}"), false));
    assert!(leaves_default_state("plain", true));
    assert!(!leaves_default_state("plain", false));
    assert!(!leaves_default_state("\x1b[31mred", true));
    // Non-ASCII text carries UTF-8 continuation bytes in 0x80..=0x9F; only a C1 control is not text.
    for text in ["한글 ── … ❯", "🚀 완료"] {
        assert_eq!(row_from_default_state(&format!("{text}{reset}")), text);
        assert!(leaves_default_state(text, true));
    }
    let c1 = format!("text\u{9b}31m{reset}");
    assert_eq!(row_from_default_state(&c1), c1);
    assert!(!leaves_default_state("text\u{9b}31m", true));
}
